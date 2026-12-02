package app.myco.ble

import android.os.Looper
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.ProcessLifecycleOwner
import app.myco.core.AppCoreClient
import app.myco.core.NearbyBeacon
import java.time.Duration
import org.junit.Before
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowLooper

/** Real beacon, radio and process lifecycle; JNI client is the only double. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [29])
@LooperMode(LooperMode.Mode.PAUSED)
class NearbyBeaconTest {
    private val radios = mutableListOf<BleRadio>()
    private val client = AppCoreClient()
    private val lifecycle get() = ProcessLifecycleOwner.get().lifecycle as LifecycleRegistry
    private lateinit var worker: ShadowLooper
    private lateinit var workerLooper: Looper

    @Before fun freshProcessState() {
        // Kotlin process singletons survive Robolectric's per-test Android reset.
        // Reset only between tests, never to drive the behavior under test.
        for (name in listOf("started", "foreground", "flushQueued")) {
            NearbyBeacon::class.java.getDeclaredField(name).apply { isAccessible = true }.setBoolean(null, false)
        }
        val owner = ProcessLifecycleOwner.get()
        owner.javaClass.getDeclaredField("registry").apply { isAccessible = true }
            .set(owner, LifecycleRegistry(owner))
        BleRadio.nearbySecret = null
    }

    private fun start(visible: Boolean = true) {
        lifecycle.currentState = if (visible) Lifecycle.State.STARTED else Lifecycle.State.CREATED
        val previousLoopers = ShadowLooper.getAllLoopers().toSet()
        NearbyBeacon.start(client)
        shadowOf(Looper.getMainLooper()).idle()
        workerLooper = ShadowLooper.getAllLoopers().single { it !in previousLoopers && it.thread.name == "myco-nearby-beacon" }
        worker = shadowOf(workerLooper)
        worker.pause()
        worker.idle()
    }

    private fun radio() = BleRadio(RuntimeEnvironment.getApplication()).also { radios.add(it) }

    @After fun cleanup() {
        radios.forEach { it.shutdown() }
        // quitUnchecked is unsupported by Robolectric's PAUSED looper shadow.
        if (::workerLooper.isInitialized) workerLooper.quit()
    }

    @Test fun absentRadioLeavesNoPeriodicWork() {
        start()
        assertEquals(0, client.reads)
        assertEquals("no radio must leave the worker queue empty", Duration.ZERO, worker.nextScheduledTaskTime)
    }

    private fun advance(ms: Long) { worker.idleFor(Duration.ofMillis(ms)) }

    @Test fun radioAlreadyPresentAtBeaconStartupIsRead() {
        radio()
        start()
        assertTrue(client.reads >= 1)
        assertEquals(client.secret, BleRadio.nearbySecret)
    }

    @Test fun shutdownCancelsTimerAndForegroundDoesNotUnparkIt() {
        start()
        val radio = radio()
        worker.idle()
        radio.shutdown()
        worker.idle()
        assertEquals(Duration.ZERO, worker.nextScheduledTaskTime)
        val reads = client.reads
        lifecycle.currentState = Lifecycle.State.CREATED
        lifecycle.currentState = Lifecycle.State.STARTED
        worker.idle()
        advance(60_000)
        assertEquals(reads, client.reads)
        assertEquals(Duration.ZERO, worker.nextScheduledTaskTime)
    }

    @Test fun replacementAndStaleShutdownKeepOneFreshPollingChain() {
        start()
        val old = radio()
        radio()
        old.shutdown()
        worker.idle()
        assertEquals(1, client.reads)
        client.secret = "11223344"
        advance(2_000)
        assertEquals(2, client.reads)
        assertEquals(client.secret, BleRadio.nearbySecret)
        advance(2_000)
        assertEquals(3, client.reads)
    }

    @Test fun replacementDuringReadRefreshesImmediatelyAndKeepsOnePollingChain() {
        start()
        val old = radio()
        client.duringRead = {
            radio()
            old.shutdown() // A stale shutdown must not park the replacement.
            client.secret = "11223344"
        }
        worker.idle()
        // The first read returns its captured, old secret. The replacement's
        // queued refresh must read again now, not wait for that poll's timer.
        assertEquals(2, client.reads)
        assertEquals("11223344", BleRadio.nearbySecret)
        advance(1_999)
        assertEquals(2, client.reads)
        advance(1)
        assertEquals(3, client.reads)
        advance(2_000)
        assertEquals(4, client.reads)
    }

    @Test fun shutdownDuringReadCancelsTheTimerPostedWhenReadReturns() {
        start()
        val active = radio()
        client.duringRead = { active.shutdown() }
        worker.idle()
        assertEquals(1, client.reads)
        assertFalse(BleRadio.running)
        assertEquals("shutdown must cancel even a timer posted after its signal", Duration.ZERO, worker.nextScheduledTaskTime)
        lifecycle.currentState = Lifecycle.State.CREATED
        lifecycle.currentState = Lifecycle.State.STARTED
        worker.idle()
        advance(60_000)
        assertEquals(1, client.reads)
        assertEquals(Duration.ZERO, worker.nextScheduledTaskTime)
        // Parking after an in-flight read must not prevent a later wake-up.
        client.secret = "aabbccdd"
        radio()
        worker.idle()
        assertEquals(2, client.reads)
        assertEquals("aabbccdd", BleRadio.nearbySecret)
        advance(2_000)
        assertEquals(3, client.reads)
    }

    @Test fun startThenStopBeforeWorkerRunsDoesNotReadOrLeaveTimer() {
        start()
        radio().shutdown()
        worker.idle()
        assertEquals(0, client.reads)
        assertEquals(Duration.ZERO, worker.nextScheduledTaskTime)
    }

    @Test fun foregroundReturnRefreshesImmediatelyAndBackgroundUsesSlowInterval() {
        start(false)
        radio()
        worker.idle()
        assertEquals(1, client.reads)
        advance(2_000)
        assertEquals(1, client.reads)
        advance(8_000)
        assertEquals(2, client.reads)
        lifecycle.currentState = Lifecycle.State.STARTED
        worker.idle()
        assertEquals(3, client.reads)
        advance(2_000)
        assertEquals(4, client.reads)
        lifecycle.currentState = Lifecycle.State.CREATED
        advance(2_000) // The already queued fast tick observes background.
        assertEquals(5, client.reads)
        advance(9_999)
        assertEquals(5, client.reads)
        advance(1)
        assertEquals(6, client.reads)
    }

    @Test fun emptySecretAndReadFailureRetainSlowRetryAndForegroundRecovery() {
        start()
        client.secret = ""
        radio()
        worker.idle()
        assertNull(BleRadio.nearbySecret)
        advance(2_000)
        assertEquals(1, client.reads)
        client.failRead = true
        advance(8_000)
        assertEquals(2, client.reads)
        client.failRead = false
        client.secret = "12345678"
        advance(9_999)
        assertEquals(2, client.reads)
        advance(1)
        assertEquals(3, client.reads)
        assertEquals(client.secret, BleRadio.nearbySecret)
        advance(2_000)
        assertEquals(4, client.reads)
    }

    @Test fun heardSecretsStillFlushWhilePollIsParked() {
        start()
        BleRadio.onNearbySecret!!.invoke("01020304")
        BleRadio.onNearbySecret!!.invoke("01020304")
        BleRadio.onNearbySecret!!.invoke("11223344")
        advance(999)
        assertTrue(client.heard.isEmpty())
        advance(1)
        assertEquals(listOf("01020304,11223344"), client.heard)
        assertEquals(0, client.reads)
        assertEquals(Duration.ZERO, worker.nextScheduledTaskTime)
    }

    @Test fun repeatedStartDoesNotReplaceTheClientOrDuplicatePolling() {
        start()
        val other = AppCoreClient()
        NearbyBeacon.start(other)
        radio()
        worker.idle()
        advance(2_000)
        assertEquals(2, client.reads)
        assertEquals(0, other.reads)
    }

    @Test fun radioAppearanceImmediatelyReadsTheLatestSecret() {
        start()
        client.secret = "aabbccdd"
        radio()
        worker.idle()
        assertEquals("radio creation must wake a parked beacon without advancing time", 1, client.reads)
        assertEquals(client.secret, BleRadio.nearbySecret)
    }
}

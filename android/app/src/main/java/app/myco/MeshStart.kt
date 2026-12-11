package app.myco

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import app.myco.ap.ApRadio
import app.myco.aware.AwareCapability
import app.myco.aware.AwareRadio
import app.myco.aware.AwareService
import app.myco.ble.BleRadio
import app.myco.ble.BleService
import app.myco.core.MycoCore
import app.myco.core.NativeActions
import app.myco.onboarding.SystemAsk
import app.myco.usb.UsbAccessoryActivity
import app.myco.usb.UsbHostWatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Brings the mesh up for the process, whatever started it.
 *
 * It used to come up only from [MainActivity], so a process started any other
 * way had no mesh: a napplet or nsite opened from its home-screen icon, a
 * share into Myco, a restart after Android reclaimed the process, a reboot.
 * Now [MycoApplication] calls [ensure] as the process starts, [BootReceiver]
 * after a reboot, and [MainActivity] on launch and when the intro finishes.
 *
 * Asks for nothing: every lane starts only if the user left it on and Android
 * already allowed it, and nothing while the FIPS app holds it off ([FipsApp]).
 * Nothing starts before the intro has been seen, so a fresh install still says
 * what Myco is before any radio or prompt. Idempotent:
 * each service's `start` is, [ApRadio] and the USB watcher are process-wide,
 * and `startNode` does nothing to a running node.
 */
object MeshStart {
    private const val TAG = "MycoMeshStart"

    /** [startBleWhenNodeUp]: how many 500 ms waits for the node before BLE starts anyway. */
    private const val NODE_UP_RETRIES = 20
    private const val NODE_UP_RETRY_MS = 500L

    /**
     * [introDone]: the intro just finished, before its flag may be written.
     * [bleNow]: start BLE here, before the node; false when the caller starts
     * it with [startBleWhenNodeUp] because a previous node may still be
     * draining. Blocks on the core: off the main thread where it can be.
     */
    fun ensure(context: Context, introDone: Boolean = false, bleNow: Boolean = true) {
        val app = context.applicationContext
        val prefs = app.getSharedPreferences("myco_prefs", Context.MODE_PRIVATE)
        if (!introDone && !prefs.getBoolean(MainActivity.PREF_INTRO_SEEN, false)) return
        val core = MycoCore.client(app)
        // What the node needs to know before it starts. A compile-time
        // property of the core; the mesh-only preference; what this chipset's
        // Aware can carry (null leaves the last known answer).
        BleRadio.multipathCore = core.state().multipathCore
        core.dispatch(NativeActions.setOfflineOnly(prefs.getBoolean(MainActivity.PREF_OFFLINE_ONLY, false)))
        AwareCapability.supportedDataPaths(app)?.let { core.dispatch(NativeActions.setAwareDataPaths(it)) }

        if (FipsApp.holdsMeshOff(app)) return

        // The LAN lane: Wi-Fi watch always, browse and advert per Settings.
        val lan = prefs.getBoolean(MainActivity.PREF_LAN, true)
        ApRadio.ensureStarted(app, enabled = lan)
        // Already started, but switched off when the FIPS app was installed.
        ApRadio.setEnabled(lan)
        // Phones plugged in while this phone is USB host.
        UsbHostWatcher.ensureStarted(app)
        // The radios are foreground services: Android refuses to start one
        // from some background starts. Then the next start of the app tries
        // again; the node below runs regardless.
        if (bleNow && prefs.getBoolean(MainActivity.PREF_BLE, true) && SystemAsk.granted(app, SystemAsk.ble())) {
            runCatching { BleService.start(app) }.onFailure { Log.w(TAG, "BLE lane not started", it) }
        }
        if (prefs.getBoolean(MainActivity.PREF_AWARE, true) &&
            AwareRadio.isSupported(app) &&
            SystemAsk.granted(app, SystemAsk.wifiNearby())
        ) {
            runCatching { AwareService.start(app) }.onFailure { Log.w(TAG, "Aware lane not started", it) }
        }
        // The node follows the mesh master switch; the radio switches only
        // gate their radios.
        if (prefs.getBoolean(MainActivity.PREF_MESH, true)) core.dispatch(NativeActions.startNode())
    }

    /**
     * Turn the mesh switch on and bring it up, from anywhere in the app (a
     * napplet window's "the mesh is off" sheet). The same as flipping it in
     * Settings, minus the setup popup: what the radios still lack is asked
     * for there, next time the main screen opens. The sheet gives the FIPS
     * app's warning. The core is called on
     * [Dispatchers.IO] in [scope]; BLE waits for the node, as in Settings.
     */
    fun turnOn(context: Context, scope: CoroutineScope) {
        val app = context.applicationContext
        if (FipsApp.holdsMeshOff(app)) FipsApp.allowBeside(app)
        app.getSharedPreferences("myco_prefs", Context.MODE_PRIVATE).edit()
            .putBoolean(MainActivity.PREF_MESH, true).apply()
        scope.launch {
            withContext(Dispatchers.IO) { ensure(app, introDone = true, bleNow = false) }
            // The stopped node closed its USB link; the cable is still in.
            UsbAccessoryActivity.reattachAttached(app)
            startBleWhenNodeUp(app)
        }
    }

    /**
     * Start the BLE radio, but not before the node is actually running.
     *
     * The order is load-bearing. The byte-bridge's scan and accept receivers are
     * single-take: whichever transport resolves the bridge first keeps them for
     * good. Creating the radio while the previous node is still draining hands
     * the fresh bridge to the *dying* transport, and the node that replaces it
     * comes up deaf — advertising normally, scanning normally, and receiving
     * nothing. Waiting for `nodeRunning` means the new transport is the one that
     * takes them.
     *
     * A stop that has to drain first can hold the start back for a couple of
     * seconds; out of retries, BLE starts anyway rather than staying off. A
     * bridge that arrives late is picked up in place — the running scanner
     * re-resolves the slot and takes the new receivers. Not before the BLE
     * switch is on and Android allowed it: the setup popup asks, and starts it
     * when it lands. The core is read on [Dispatchers.IO].
     */
    suspend fun startBleWhenNodeUp(context: Context) {
        val app = context.applicationContext
        val prefs = app.getSharedPreferences("myco_prefs", Context.MODE_PRIVATE)
        val core = MycoCore.client(app)
        for (attempt in 0..NODE_UP_RETRIES) {
            // Switched off again while waiting.
            if (!FipsApp.meshOn(app)) return
            if (!prefs.getBoolean(MainActivity.PREF_BLE, true)) return
            if (!SystemAsk.granted(app, SystemAsk.ble())) return
            if (attempt == NODE_UP_RETRIES || withContext(Dispatchers.IO) { core.state().nodeRunning }) break
            delay(NODE_UP_RETRY_MS)
        }
        BleService.start(app)
    }
}

/** Starts the mesh after a reboot (and after Myco is updated). */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.action) {
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED -> MeshStart.ensure(context)
        }
    }
}

/** The process: brings the mesh up as it starts, see [MeshStart]. */
class MycoApplication : android.app.Application() {
    override fun onCreate() {
        super.onCreate()
        FipsApp.watch(this)
        MeshStart.ensure(this)
    }
}

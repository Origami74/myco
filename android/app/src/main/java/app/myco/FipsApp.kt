package app.myco

import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.util.Log
import app.myco.ap.ApRadio
import app.myco.aware.AwareService
import app.myco.ble.BleService
import app.myco.core.MycoCore
import app.myco.core.NativeActions
import app.myco.usb.UsbAccessoryActivity
import app.myco.usb.UsbDeviceActivity
import app.myco.usb.UsbService
import app.myco.vpn.MycoVpnService

/**
 * The FIPS app (fips-android): a FIPS node for the whole phone. Its node and
 * Myco's want the same radios, USB attach intents and VPN slot, so installing
 * it switches Myco's mesh off: no node, no radios, no VPN, no USB handlers.
 * The user can turn it back on past a warning that the two may conflict
 * ([allowBeside]), and that choice holds until they turn it off again or the
 * FIPS app is gone. Myco does not use the FIPS app's node yet.
 *
 * The mesh switch's saved value is left as it was: uninstall (or disable) the
 * FIPS app and Myco's mesh comes back.
 */
object FipsApp {
    private const val TAG = "MycoFipsApp"
    private const val PACKAGE = "org.fips.node"

    /** The user turned Myco's mesh on beside the FIPS app, warned. */
    private const val PREF_BESIDE = "mesh_beside_fips_app"

    /** Why the mesh is off, where it can be seen. */
    const val WHY_OFF = "Off because the FIPS app is installed"

    /** What turning it on anyway may do. */
    const val WARNING = "The FIPS app may be using the same radios. Running both can cause problems in both."

    /** Installed and not disabled. Needs the manifest's `<queries>` entry. */
    fun installed(context: Context): Boolean =
        runCatching { context.packageManager.getApplicationInfo(PACKAGE, 0).enabled }.getOrDefault(false)

    /** Whether it keeps Myco's mesh off: installed, and not turned on beside it. */
    fun holdsMeshOff(context: Context): Boolean =
        installed(context) && !prefs(context).getBoolean(PREF_BESIDE, false)

    /** Whether Myco runs its mesh: the switch is on and the FIPS app doesn't hold it off. */
    fun meshOn(context: Context): Boolean =
        prefs(context).getBoolean(MainActivity.PREF_MESH, true) && !holdsMeshOff(context)

    /** The user turns Myco's mesh on beside the FIPS app, having read [WARNING]. */
    fun allowBeside(context: Context) {
        prefs(context).edit().putBoolean(PREF_BESIDE, true).apply()
        offerUsb(context, true)
    }

    /**
     * The user turned Myco's mesh off. With the FIPS app installed that also
     * ends [allowBeside] and stops everything, or Myco's other radios would
     * keep running, and all of them come back at its next start. True if so;
     * false leaves it to the caller.
     */
    fun meshTurnedOff(context: Context): Boolean {
        if (!installed(context)) return false
        val app = context.applicationContext
        prefs(app).edit().remove(PREF_BESIDE).apply()
        settle(app)
        standDown(app)
        return true
    }

    /**
     * The FIPS app went, maybe with Myco out of sight, where Android can
     * refuse to start the radios. Read and written on the main thread.
     */
    private var radiosDue = false

    /** Myco is in sight again: start what Android may have refused. */
    fun startDueRadios(context: Context) {
        if (!radiosDue) return
        radiosDue = false
        if (meshOn(context)) MeshStart.ensure(context)
    }

    private fun prefs(context: Context) = context.getSharedPreferences("myco_prefs", Context.MODE_PRIVATE)

    /** Follow the FIPS app being installed and removed. Once, as the process starts. */
    fun watch(app: Context) {
        settle(app)
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                if (intent.data?.schemeSpecificPart != PACKAGE) return
                // An update removes and adds it again: not gone.
                if (intent.action == Intent.ACTION_PACKAGE_REMOVED &&
                    intent.getBooleanExtra(Intent.EXTRA_REPLACING, false)
                ) {
                    return
                }
                Log.i(TAG, "FIPS app ${if (installed(app)) "installed" else "gone"}")
                settle(app)
                radiosDue = meshOn(app)
                if (holdsMeshOff(app)) {
                    standDown(app)
                } else if (radiosDue) {
                    MeshStart.ensure(app)
                }
            }
        }
        val filter = IntentFilter(Intent.ACTION_PACKAGE_ADDED).apply {
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_CHANGED)
            addDataScheme("package")
        }
        // System broadcasts: no export flag needed.
        app.registerReceiver(receiver, filter)
    }

    /** Forget the choice of a FIPS app that is gone, and set the USB handlers. */
    private fun settle(app: Context) {
        if (!installed(app)) prefs(app).edit().remove(PREF_BESIDE).apply()
        offerUsb(app, !holdsMeshOff(app))
    }

    /** Stop everything [MeshStart.ensure] and the Settings switches start. */
    private fun standDown(app: Context) {
        if (MycoVpnService.isUp()) runCatching { MycoVpnService.stop(app) }
        // The node before its radios: it says goodbye to its peers over them.
        MycoCore.client(app).dispatch(NativeActions.stopNode())
        // Asked to stop, not stopService: that would crash the app if one of
        // them still has a start queued. Android refuses the ask only with
        // Myco in the background and no service of its own running.
        for (stop in listOf<(Context) -> Unit>(BleService::stop, AwareService::stop, UsbService::stop)) {
            runCatching { stop(app) }.onFailure { Log.w(TAG, "radio not stopped", it) }
        }
        ApRadio.setEnabled(false)
    }

    /**
     * Whether Android offers Myco a plugged-in phone. Off, the FIPS app is the
     * only one offered and no chooser comes up. Android remembers it.
     */
    private fun offerUsb(app: Context, offer: Boolean) {
        val want = if (offer) {
            PackageManager.COMPONENT_ENABLED_STATE_DEFAULT
        } else {
            PackageManager.COMPONENT_ENABLED_STATE_DISABLED
        }
        for (activity in listOf(UsbAccessoryActivity::class.java, UsbDeviceActivity::class.java)) {
            val name = ComponentName(app, activity)
            if (app.packageManager.getComponentEnabledSetting(name) == want) continue
            app.packageManager.setComponentEnabledSetting(name, want, PackageManager.DONT_KILL_APP)
        }
    }
}

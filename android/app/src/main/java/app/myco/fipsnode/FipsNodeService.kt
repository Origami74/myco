package app.myco.fipsnode

import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Binder
import android.os.Bundle
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.Log
import app.myco.core.NativeCore
import org.fips.IFipsNode
import org.json.JSONObject

/**
 * Myco's node, for other FIPS apps on the device: bound with
 * `Intent("org.fips.NODE")`, guarded by [PERMISSION].
 *
 * An app that binds it gets a packet pipe and its ports, and runs its own
 * netstack (`fips_host::share::Client`) on the pipe. No VPN in either app.
 * Every packet goes through Myco's core (`myco-core/src/node_share.rs`),
 * which checks its source and keeps each app to its own ports.
 *
 * Off by default: the component is disabled until the user turns on
 * "Let other FIPS apps use this node" ([NodeSharing]).
 */
class FipsNodeService : Service() {

    override fun onCreate() {
        super.onCreate()
        NativeCore.nodeShareSetEnabled(NodeSharing.enabled(this))
    }

    override fun onBind(intent: Intent): IBinder? =
        if (intent.action == ACTION && NodeSharing.enabled(this)) binder else null

    private val binder = object : IFipsNode.Stub() {
        override fun protocolVersion(): Int = PROTOCOL_VERSION

        override fun attach(info: Bundle): ParcelFileDescriptor? {
            val uid = caller()
            val answer = JSONObject(NativeCore.nodeShareAttach(uid))
            if (answer.has("error")) {
                info.putString("error", answer.getString("error"))
                return null
            }
            info.putString("grant", answer.getJSONObject("grant").toString())
            Log.i(TAG, "attached uid $uid (${packageManager.getNameForUid(uid)})")
            // The core handed us the client's end. As a return value it is
            // written with PARCELABLE_WRITE_RETURN_VALUE, which closes our copy.
            return ParcelFileDescriptor.adoptFd(answer.getInt("fd"))
        }

        override fun request(requestJson: String): String =
            NativeCore.nodeShareRequest(caller(), requestJson)

        override fun resolve(npub: String): String =
            request(JSONObject().put("op", "resolve").put("npub", npub).toString())

        override fun listen(port: Int): String =
            request(JSONObject().put("op", "listen").put("port", port).toString())

        override fun status(): String = request(JSONObject().put("op", "status").toString())

        override fun detach() {
            NativeCore.nodeShareDetach(caller())
        }

        /** The calling app's uid, once it is still allowed in. A revoked
         *  permission or the switch turned off ends a binding made before. */
        private fun caller(): Int {
            enforceCallingPermission(PERMISSION, "using this device's FIPS node")
            if (!NodeSharing.enabled(this@FipsNodeService)) {
                throw SecurityException("sharing this FIPS node is turned off")
            }
            return Binder.getCallingUid()
        }
    }

    companion object {
        private const val TAG = "FipsNodeService"
        const val ACTION = "org.fips.NODE"
        const val PERMISSION = "org.fips.permission.USE_NODE"
        const val PROTOCOL_VERSION = 1
    }
}

/**
 * "Let other FIPS apps use this node". Off unless the user turns it on; the
 * switch enables the [FipsNodeService] component itself, so while it is off
 * no other app can even find the service.
 */
object NodeSharing {
    const val PREF = "share_node"

    private fun prefs(context: Context) =
        context.getSharedPreferences("myco_prefs", Context.MODE_PRIVATE)

    fun enabled(context: Context): Boolean = prefs(context).getBoolean(PREF, false)

    fun setEnabled(context: Context, enabled: Boolean) {
        prefs(context).edit().putBoolean(PREF, enabled).apply()
        context.packageManager.setComponentEnabledSetting(
            ComponentName(context, FipsNodeService::class.java),
            if (enabled) {
                PackageManager.COMPONENT_ENABLED_STATE_ENABLED
            } else {
                PackageManager.COMPONENT_ENABLED_STATE_DISABLED
            },
            PackageManager.DONT_KILL_APP,
        )
        // Off: every attached app is let go now, not at its next call.
        NativeCore.nodeShareSetEnabled(enabled)
    }
}

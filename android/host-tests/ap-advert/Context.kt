package android.content

import android.net.ConnectivityManager
import android.net.nsd.NsdManager

class Context(val connectivity: ConnectivityManager, val nsd: NsdManager) {
    val applicationContext get() = this
    fun getSystemService(name: String): Any? = when (name) {
        CONNECTIVITY_SERVICE -> connectivity
        NSD_SERVICE -> nsd
        else -> null
    }
    companion object {
        const val CONNECTIVITY_SERVICE = "connectivity"
        const val NSD_SERVICE = "nsd"
        const val WIFI_SERVICE = "wifi"
    }
}

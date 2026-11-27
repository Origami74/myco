package android.net

import android.os.Handler

class Network(val id: Int)
class NetworkCapabilities {
    val transportInfo: Any? = null
    companion object { const val TRANSPORT_WIFI = 1 }
}
class NetworkRequest {
    class Builder {
        fun addTransportType(type: Int) = this
        fun build() = NetworkRequest()
    }
}
class ConnectivityManager {
    lateinit var callback: NetworkCallback
    lateinit var handler: Handler
    open class NetworkCallback(flags: Int = 0) {
        open fun onAvailable(network: Network) {}
        open fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {}
        open fun onLost(network: Network) {}
        companion object { const val FLAG_INCLUDE_LOCATION_INFO = 1 }
    }
    fun registerNetworkCallback(request: NetworkRequest, callback: NetworkCallback, handler: Handler) {
        this.callback = callback
        this.handler = handler
    }
}

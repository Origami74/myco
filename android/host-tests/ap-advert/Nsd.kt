package android.net.nsd

import java.net.InetAddress

class NsdServiceInfo {
    var serviceName = ""
    var serviceType = ""
    var port = 0
    val attributes = mutableMapOf<String, ByteArray>()
    val hostAddresses = emptyList<InetAddress>()
    val host: InetAddress? = null
    fun setAttribute(key: String, value: String) { attributes[key] = value.toByteArray() }
}
class NsdManager {
    interface RegistrationListener {
        fun onServiceRegistered(registered: NsdServiceInfo)
        fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int)
        fun onServiceUnregistered(serviceInfo: NsdServiceInfo)
        fun onUnregistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int)
    }
    interface DiscoveryListener {
        fun onDiscoveryStarted(serviceType: String)
        fun onStartDiscoveryFailed(serviceType: String, errorCode: Int)
        fun onServiceFound(info: NsdServiceInfo)
        fun onServiceLost(info: NsdServiceInfo)
        fun onDiscoveryStopped(serviceType: String)
        fun onStopDiscoveryFailed(serviceType: String, errorCode: Int)
    }
    interface ResolveListener {
        fun onServiceResolved(info: NsdServiceInfo)
        fun onResolveFailed(info: NsdServiceInfo, errorCode: Int)
    }
    val registrations = mutableListOf<RegistrationListener>()
    val unregistrations = mutableListOf<RegistrationListener>()
    val infos = mutableListOf<NsdServiceInfo>()
    var throwOnRegister = false
    fun registerService(info: NsdServiceInfo, protocol: Int, listener: RegistrationListener) {
        registrations += listener
        infos += info
        if (throwOnRegister) throw IllegalStateException("NSD unavailable")
    }
    fun unregisterService(listener: RegistrationListener) { unregistrations += listener }
    fun discoverServices(type: String, protocol: Int, listener: DiscoveryListener) {}
    fun stopServiceDiscovery(listener: DiscoveryListener) {}
    fun resolveService(info: NsdServiceInfo, listener: ResolveListener) {}
    fun stopServiceResolution(listener: ResolveListener) {}
    companion object { const val PROTOCOL_DNS_SD = 1; const val FAILURE_ALREADY_ACTIVE = 3 }
}

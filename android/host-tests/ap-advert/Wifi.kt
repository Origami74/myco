package android.net.wifi

class WifiInfo { val ssid: String? = null }
class WifiManager {
    val connectionInfo: WifiInfo? = null
    companion object { const val UNKNOWN_SSID = "<unknown ssid>" }
}

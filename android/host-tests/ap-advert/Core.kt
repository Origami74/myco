package app.myco.core

import android.content.Context
import android.net.Network
import android.os.Handler

object MycoCore {
    var npub = ""
    var stateReads = 0
    class State(val ownNpub: String, val blePeers: List<Peer> = emptyList())
    class Peer(val npub: String, val connected: Boolean)
    class Client {
        fun state(): State { stateReads++; return State(npub) }
    }
    fun client(context: Context) = Client()
}
object NativeCore {
    fun awarePeerFound(npub: String, addr: String, lane: String) {}
    fun awarePeerLost(npub: String, lane: String) {}
}
class UdpSocketPin(lane: String, handler: Handler, tag: String) {
    fun start() {}
    fun bindTo(network: Network) {}
    fun clearTarget(network: Network) {}
}

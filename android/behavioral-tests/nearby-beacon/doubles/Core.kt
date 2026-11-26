package app.myco.core
import android.content.Context
import app.myco.ble.BleRadio
object MycoCore { fun client(context: Context) = Client() }
class Client {
    fun handle() = 1L
    fun dispatch(action: String) {}
    fun state() = State()
}
class State { val nodeRunning = true }
object NativeActions {
    fun nearbyHeard(batch: String) = batch
    fun setBleEnabled(enabled: Boolean) = "ble=$enabled"
    fun startNode() = "start"
}
object NativeCore {
    // Run synchronously at bridge entry: native may drive discovery before returning.
    var onBridgeNew: ((BleRadio) -> Unit)? = null
    fun bleBridgeNew(handle: Long, radio: BleRadio): Long {
        onBridgeNew?.invoke(radio)
        return 1L
    }
    fun bleBridgeClear(handle: Long) {}
    fun bleDeliverConnectResult(handle: Long, connectId: Long, ok: Boolean, addr: String, send: Int, recv: Int) = 0L
    fun bleDeliverInbound(handle: Long, addr: String, send: Int, recv: Int) = 0L
    fun bleDeliverAdvertisingState(handle: Long, active: Boolean) {}
    fun bleDeliverScanningState(handle: Long, active: Boolean) {}
    fun bleDeliverScan(handle: Long, addr: String, psm: Int, rssi: Int) {}
    fun bleDeliverAdvertName(prefix: String, name: String) {}
    fun bleChannelDeliverRecv(handle: Long, channel: Long, bytes: ByteArray, count: Int) = true
    fun bleChannelNextSend(handle: Long, channel: Long, bytes: ByteArray, timeout: Int) = 0
    fun bleChannelClosed(handle: Long, channel: Long) {}
}

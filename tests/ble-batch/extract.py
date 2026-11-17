"""Extract production methods unchanged; fail closed if their signatures disappear."""
import pathlib
import re
import sys

source = pathlib.Path('android/app/src/main/java/app/myco/ble/BleRadio.kt').read_text()
def method(signature):
    start = source.index(signature)
    brace = source.index('{', start)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == '{') - (source[end] == '}')
        end += 1
    return source[start:end]

batch = method('override fun onBatchScanResults(').replace('override fun', 'fun', 1)
handler = method('private fun handleScanResult(')
prefix = '''package app.myco.ble
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger

class Device(val address: String)
class Record(private val data: Map<Int, ByteArray>) {
    fun getServiceData(uuid: Int): ByteArray? = data[uuid]
}
class ScanResult(val device: Device, val scanRecord: Record?, val rssi: Int)
data class Delivery(val address: String, val psm: Int, val rssi: Int)
object NativeCore {
    val scans = mutableListOf<Delivery>()
    val names = mutableListOf<Pair<String, String>>()
    fun bleDeliverScan(handle: Long, address: String, psm: Int, rssi: Int) {
        scans.add(Delivery(address, psm, rssi))
    }
    fun bleDeliverAdvertName(prefix: String, name: String) { names.add(prefix to name) }
}
object SystemClock { fun elapsedRealtime() = 123L }
object Log { fun i(tag: String, message: String) {} }
class ScanHarness {
    val ADAPTER = "ble0"
    val TAG = "test"
    val PSM_SD_PARCEL_UUID = 1
    val FIPS_PARCEL_UUID = 2
    val NAME_SD_PARCEL_UUID = 3
    var scanRetries = 4
    val scanWithPsm = AtomicInteger()
    val scanWithoutPsm = AtomicInteger()
    val scanPsmAddrs = mutableSetOf<String>()
    val scanNoPsmAddrs = mutableSetOf<String>()
    var multipathCore = true
    val bridgeHandle = 1L
    data class PrefixSighting(val prefix: String, var lastSeenMs: Long)
    val nodePrefixByMac = ConcurrentHashMap<String, PrefixSighting>()
    val awarePrefixes = mutableSetOf<String>()
    val unidentifiedSightings = ConcurrentHashMap<String, Int>()
    val lastAdvertName = ConcurrentHashMap<String, String>()
    fun single(result: ScanResult) { handleScanResult(result) }
'''
def constant(name):
    match = re.search(r'const val ' + name + r' = [^\n]+', source)
    assert match is not None, f'Missing production constant: {name}'
    return match.group().replace('const val', 'val', 1)

constants = '\n'.join(
    constant(name)
    for name in ('NODE_PREFIX_BYTES', 'SIGHTINGS_BEFORE_UNIDENTIFIED_PUSH',
                 'PREFIX_PRUNE_AT', 'PREFIX_TTL_MS')
)
start = source.index('private fun nodePrefixOf(')
node_prefix = source[start:source.index('\n\n', start)]
prune = method('private fun pruneNodePrefixes(')
pathlib.Path(sys.argv[1]).write_text(
    prefix + constants + '\n' + node_prefix + '\n' + prune + '\n' + batch + '\n' + handler + '\n}\n'
)

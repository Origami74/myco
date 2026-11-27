package app.myco.ble

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothManager
import android.bluetooth.le.ScanSettings
import android.content.Context
import android.content.Intent
import android.os.Looper
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.ProcessLifecycleOwner
import app.myco.core.NativeCore
import java.time.Duration
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Real service, radio, scan settings and AndroidX lifecycle; only JNI/app shell are doubled. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [29])
@LooperMode(LooperMode.Mode.PAUSED)
class BleServiceInitializationTest {
    private val radios = mutableListOf<BleRadio>()
    private val lifecycle get() = ProcessLifecycleOwner.get().lifecycle as LifecycleRegistry

    @Before fun resetBridgeProbe() {
        NativeCore.onBridgeNew = { radio -> radios.add(radio) }
    }

    @After fun cleanup() {
        NativeCore.onBridgeNew = null
        // Also close a radio whose bridge callback assertion failed before the
        // service could adopt it, so the real radio's executors cannot leak.
        radios.forEach { it.shutdown() }
    }

    private fun adapter(context: Context) =
        (context.getSystemService(Context.BLUETOOTH_SERVICE) as BluetoothManager).adapter

    private fun assertScanMode(context: Context, expected: Int) {
        val scans = shadowOf(adapter(context).bluetoothLeScanner).activeScans
        assertEquals("exactly one scan must remain active", 1, scans.size)
        assertEquals("actual platform ScanSettings must match process visibility",
            expected, scans.single().scanSettings()!!.scanMode)
    }

    @Test fun backgroundColdStartUsesLowPowerBeforeNativeBridgeCanScan() {
        lifecycle.currentState = Lifecycle.State.CREATED
        val controller = Robolectric.buildService(BleService::class.java).create()
        try {
            val service = controller.get()
            shadowOf(adapter(service)).setState(BluetoothAdapter.STATE_ON)
            var calls = 0
            NativeCore.onBridgeNew = { radio ->
                radios.add(radio)
                calls++
                radio.startScanning()
                assertScanMode(service, ScanSettings.SCAN_MODE_LOW_POWER)
            }
            service.onStartCommand(null, 0, 1)
            assertEquals("native entry must really execute", 1, calls)
        } finally {
            controller.destroy()
        }
    }

    @Test fun visibleColdStartAndVisibilityChangesRearmRealScan() {
        lifecycle.currentState = Lifecycle.State.STARTED
        val controller = Robolectric.buildService(BleService::class.java).create()
        try {
            val service = controller.get()
            shadowOf(adapter(service)).setState(BluetoothAdapter.STATE_ON)
            NativeCore.onBridgeNew = { radio ->
                radios.add(radio)
                radio.startScanning()
                assertScanMode(service, ScanSettings.SCAN_MODE_LOW_LATENCY)
            }
            service.onStartCommand(null, 0, 1)
            assertEquals(1, radios.size)
            lifecycle.currentState = Lifecycle.State.CREATED
            assertScanMode(service, ScanSettings.SCAN_MODE_LOW_POWER)
            lifecycle.currentState = Lifecycle.State.STARTED
            assertScanMode(service, ScanSettings.SCAN_MODE_LOW_LATENCY)
            service.onStartCommand(null, 0, 2)
            assertEquals("duplicate start must not replace the radio", 1, radios.size)
        } finally {
            controller.destroy()
        }
    }

    @Test fun backgroundAdapterRecoverySeedsNewRadioBeforeNativeScan() {
        lifecycle.currentState = Lifecycle.State.STARTED
        val controller = Robolectric.buildService(BleService::class.java).create()
        try {
            val service = controller.get()
            val adapter = adapter(service)
            shadowOf(adapter).setState(BluetoothAdapter.STATE_ON)
            NativeCore.onBridgeNew = { radio ->
                radios.add(radio)
                radio.startScanning()
                assertScanMode(service, if (radios.size == 1)
                    ScanSettings.SCAN_MODE_LOW_LATENCY else ScanSettings.SCAN_MODE_LOW_POWER)
            }
            service.onStartCommand(null, 0, 1)
            lifecycle.currentState = Lifecycle.State.CREATED
            assertScanMode(service, ScanSettings.SCAN_MODE_LOW_POWER)
            fun settleAdapter(state: Int) {
                shadowOf(adapter).setState(state)
                service.sendBroadcast(Intent(BluetoothAdapter.ACTION_STATE_CHANGED)
                    .putExtra(BluetoothAdapter.EXTRA_STATE, state))
                shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(1_500))
            }
            settleAdapter(BluetoothAdapter.STATE_OFF)
            assertEquals("parking must not create a bridge", 1, radios.size)
            settleAdapter(BluetoothAdapter.STATE_ON)
            assertEquals("adapter recovery must really rebuild", 2, radios.size)
            assertNotSame(radios[0], radios[1])
            lifecycle.currentState = Lifecycle.State.STARTED
            assertScanMode(service, ScanSettings.SCAN_MODE_LOW_LATENCY)
        } finally {
            controller.destroy()
        }
    }
}

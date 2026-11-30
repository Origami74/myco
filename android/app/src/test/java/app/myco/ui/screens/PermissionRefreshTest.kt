package app.myco.ui.screens

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** Uses only the app's existing coroutines + JUnit dependencies. */
class PermissionRefreshTest {
    @Test fun `reads once on collection and never polls while idle`() = runBlocking {
        val reads = Channel<Unit>(Channel.UNLIMITED)
        val job = launch {
            permissionRefreshes(MutableStateFlow(0), MutableStateFlow(false), emptySet()) { _ -> {} }
                .collect { reads.send(Unit) }
        }
        try {
            withTimeout(2_000) { reads.receive() }
            // Longer than the removed 1s poll interval.
            assertNull(withTimeoutOrNull(1_200) { reads.receive() })
        } finally {
            job.cancelAndJoin()
        }
    }

    @Test fun `relevant preferences and clear refresh without unrelated churn`() = runBlocking {
        var notify: (String?) -> Unit = {}
        val reads = Channel<Unit>(Channel.UNLIMITED)
        val job = launch {
            permissionRefreshes(MutableStateFlow(0), MutableStateFlow(false), setOf("asked")) {
                notify = it
                val cleanup: () -> Unit = {}
                cleanup
            }.collect { reads.send(Unit) }
        }
        try {
            withTimeout(2_000) { reads.receive() }
            notify("unrelated")
            assertNull(withTimeoutOrNull(100) { reads.receive() })
            notify("asked")
            withTimeout(2_000) { reads.receive() }
            notify(null) // SharedPreferences.clear on Android R+.
            withTimeout(2_000) { reads.receive() }
        } finally {
            job.cancelAndJoin()
        }
    }

    @Test fun `prompt completion refreshes without waiting for resume`() = runBlocking {
        val revision = MutableStateFlow(0)
        val reads = Channel<Unit>(Channel.UNLIMITED)
        val job = launch {
            permissionRefreshes(revision, MutableStateFlow(false), emptySet()) { _ -> {} }
                .collect { reads.send(Unit) }
        }
        try {
            withTimeout(2_000) { reads.receive() }
            revision.value++
            withTimeout(2_000) { reads.receive() }
        } finally {
            job.cancelAndJoin()
        }
    }

    @Test fun `tunnel transitions refresh both up and down`() = runBlocking {
        val tunnel = MutableStateFlow(false)
        val reads = Channel<Unit>(Channel.UNLIMITED)
        val job = launch {
            permissionRefreshes(MutableStateFlow(0), tunnel, emptySet()) { _ -> {} }
                .collect { reads.send(Unit) }
        }
        try {
            withTimeout(2_000) { reads.receive() }
            tunnel.value = true
            withTimeout(2_000) { reads.receive() }
            tunnel.value = false
            withTimeout(2_000) { reads.receive() }
        } finally {
            job.cancelAndJoin()
        }
    }

    @Test fun `bursts during a read coalesce without cancelling the read`() = runBlocking {
        var notify: (String?) -> Unit = {}
        val firstRead = CompletableDeferred<Unit>()
        val finishFirstRead = CompletableDeferred<Unit>()
        val completed = Channel<Unit>(Channel.UNLIMITED)
        var started = 0
        val job = launch {
            permissionRefreshes(MutableStateFlow(0), MutableStateFlow(false), setOf("asked")) {
                notify = it
                val cleanup: () -> Unit = {}
                cleanup
            }.collect {
                started++
                if (started == 1) {
                    firstRead.complete(Unit)
                    finishFirstRead.await()
                }
                completed.send(Unit)
            }
        }
        try {
            withTimeout(2_000) { firstRead.await() }
            repeat(20) { notify("asked") }
            finishFirstRead.complete(Unit)
            withTimeout(2_000) { repeat(2) { completed.receive() } }
            assertNull(withTimeoutOrNull(100) { completed.receive() })
            assertEquals(2, started)
        } finally {
            job.cancelAndJoin()
        }
    }

    @Test fun `cancellation releases listeners and resume reads fresh state`() = runBlocking {
        val revision = MutableStateFlow(0)
        val tunnel = MutableStateFlow(false)
        var notify: (String?) -> Unit = {}
        var listeners = 0
        val reads = Channel<Pair<Int, Boolean>>(Channel.UNLIMITED)
        val refreshes = permissionRefreshes(revision, tunnel, setOf("asked")) {
            listeners++
            notify = it
            val cleanup: () -> Unit = { listeners-- }
            cleanup
        }
        var job = launch { refreshes.collect { reads.send(revision.value to tunnel.value) } }
        try {
            assertEquals(0 to false, withTimeout(2_000) { reads.receive() })
            assertEquals(1, listeners)
            assertEquals(1, revision.subscriptionCount.value)
            assertEquals(1, tunnel.subscriptionCount.value)
            job.cancelAndJoin()
            assertEquals(0, listeners)
            assertEquals(0, revision.subscriptionCount.value)
            assertEquals(0, tunnel.subscriptionCount.value)
            notify("asked") // Late callback after unregister.
            revision.value++
            tunnel.value = true
            assertNull(withTimeoutOrNull(100) { reads.receive() })
            job = launch { refreshes.collect { reads.send(revision.value to tunnel.value) } }
            assertEquals(1 to true, withTimeout(2_000) { reads.receive() })
            assertEquals(1, listeners)
        } finally {
            job.cancelAndJoin()
        }
        assertEquals(0, listeners)
    }
}

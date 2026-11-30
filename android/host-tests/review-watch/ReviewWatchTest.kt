package app.myco

import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import kotlinx.coroutines.*
import kotlinx.coroutines.test.*
import org.junit.Assert.*
import org.junit.Test

/** Runs the verbatim production watchReview method; only JNI, clock and IO are test seams. */
@OptIn(ExperimentalCoroutinesApi::class)
class ReviewWatchTest {
    private fun scenario(block: TestScope.(ReviewWindow) -> Unit) = runTest {
        Dispatchers.io = StandardTestDispatcher(testScheduler)
        kotlinx.coroutines.Dispatchers.setMain(Dispatchers.io)
        SystemClock.now = { testScheduler.currentTime }
        val window = ReviewWindow()
        try { block(window) } finally {
            window.registry.currentState = Lifecycle.State.DESTROYED
            runCurrent()
            kotlinx.coroutines.Dispatchers.resetMain()
        }
    }

    @Test fun disappearanceTerminatesWatcherAcrossRestarts() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        val watcher = w.reviewWatch!!
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        w.client.slot = null
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        assertNull(w.review)
        assertTrue("Terminal empty must end the outer watcher", watcher.isCompleted)
        val before = w.client.reads
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        w.client.slot = "unrelated"
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        advanceTimeBy(800); runCurrent()
        assertEquals(before, w.client.reads)
        assertNull(w.review)
    }

    @Test fun createdWaitsForStartAndKeeps400msCadence() = scenario { w ->
        w.registry.currentState = Lifecycle.State.CREATED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        advanceTimeBy(1200); runCurrent()
        assertEquals(0, w.client.reads)
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        assertEquals(1, w.client.reads)
        advanceTimeBy(399); runCurrent()
        assertEquals(1, w.client.reads)
        advanceTimeBy(1); runCurrent()
        assertEquals(2, w.client.reads)
    }

    @Test fun appearanceDeadlineIsNotRenewedByStop() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.watchReview(); runCurrent()
        advanceTimeBy(400); runCurrent()
        assertTrue(w.reviewWatch!!.isActive)
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        advanceTimeBy(3000); runCurrent()
        val before = w.client.reads
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        assertEquals(before + 1, w.client.reads)
        assertTrue("Original appearance grace expired while stopped", w.reviewWatch!!.isCompleted)
    }

    @Test fun seenSurvivesStopWithinAppearanceGrace() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        advanceTimeBy(100); runCurrent()
        w.client.slot = null
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        assertNull(w.review)
        assertTrue(w.reviewWatch!!.isCompleted)
    }

    @Test fun repeatedWatchReplacesRatherThanDuplicatesPolling() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        val old = w.reviewWatch!!
        w.watchReview(); w.watchReview(); runCurrent()
        assertTrue(old.isCancelled)
        val before = w.client.reads
        advanceTimeBy(1200); runCurrent()
        assertEquals(before + 3, w.client.reads)
    }

    @Test fun addedAndErrorRemainWatchedUntilExplicitCancellation() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "added"
        w.watchReview(); runCurrent()
        advanceTimeBy(400); runCurrent()
        assertEquals(2, w.client.reads)
        assertEquals("added", w.review)
        w.client.slot = "error"
        advanceTimeBy(400); runCurrent()
        assertEquals("error", w.review)
        assertTrue(w.reviewWatch!!.isActive)
        // Same cancellation used by dismiss/open; does not exercise their UI handlers.
        w.reviewWatch!!.cancel(); runCurrent()
        val before = w.client.reads
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        advanceTimeBy(800); runCurrent()
        assertEquals(before, w.client.reads)
    }

    @Test fun destroyEndsPollingAndPublications() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        w.registry.currentState = Lifecycle.State.DESTROYED; runCurrent()
        val before = w.client.reads
        val publications = w.publications.toList()
        advanceTimeBy(4000); runCurrent()
        assertEquals(before, w.client.reads)
        assertEquals(publications, w.publications)
        assertTrue(w.reviewWatch!!.isCompleted)
    }

    @Test fun blockingSnapshotAcrossStopIsDiscardedBeforeFreshRestart() = scenario { w ->
        val executor = java.util.concurrent.Executors.newSingleThreadExecutor()
        val io = executor.asCoroutineDispatcher()
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        Dispatchers.io = io
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "stale"
        w.client.beforeReturn = {
            entered.countDown()
            check(release.await(5, java.util.concurrent.TimeUnit.SECONDS))
        }
        try {
            w.watchReview(); runCurrent()
            assertTrue(entered.await(5, java.util.concurrent.TimeUnit.SECONDS))
            w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
            advanceTimeBy(1600); runCurrent()
            w.client.slot = "fresh"
            w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
            assertEquals("Restart waits for the cancelled blocking child", 1, w.client.reads)
            assertTrue(w.publications.isEmpty())
            w.client.beforeReturn = null
            release.countDown()
            executor.submit {}.get(5, java.util.concurrent.TimeUnit.SECONDS)
            runCurrent()
            executor.submit {}.get(5, java.util.concurrent.TimeUnit.SECONDS)
            runCurrent()
            assertEquals(2, w.client.reads)
            assertEquals(listOf("fresh"), w.publications)
        } finally {
            release.countDown()
            w.reviewWatch?.cancel()
            executor.submit {}.get(5, java.util.concurrent.TimeUnit.SECONDS)
            runCurrent()
            io.close()
        }
    }

    @Test fun stoppedWindowDoesNotReadAndStartRefreshesImmediately() = scenario { w ->
        w.registry.currentState = Lifecycle.State.STARTED
        w.client.slot = "fetching"
        w.watchReview(); runCurrent()
        assertEquals(1, w.client.reads)
        advanceTimeBy(400); runCurrent()
        assertEquals(2, w.client.reads)
        w.registry.currentState = Lifecycle.State.CREATED; runCurrent()
        val before = w.client.reads
        advanceTimeBy(4000); runCurrent()
        assertEquals("STOPPED must not poll full core state", before, w.client.reads)
        w.client.slot = "added"
        w.registry.currentState = Lifecycle.State.STARTED; runCurrent()
        assertEquals(before + 1, w.client.reads)
        assertEquals("added", w.review)
    }
}

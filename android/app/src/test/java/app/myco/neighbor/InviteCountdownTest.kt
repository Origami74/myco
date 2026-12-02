package app.myco.neighbor

import androidx.lifecycle.Lifecycle
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Delay
import kotlinx.coroutines.InternalCoroutinesApi
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import org.junit.Assert.assertEquals
import org.junit.Test
import java.util.PriorityQueue
import kotlin.coroutines.CoroutineContext
import kotlin.coroutines.resume

class InviteCountdownTest {
    @Test
    fun ticksThroughExpiryThenLeavesNoTimer() {
        val time = VirtualTime()
        val scope = CoroutineScope(time)
        val states = MutableStateFlow(Lifecycle.State.STARTED)
        val ticks = mutableListOf<Long>()
        try {
            scope.launch { runInviteCountdown(states, 103, { 100 + time.now / 1000 }, ticks::add) }
            time.advanceTo(10_000)
            assertEquals(listOf(100L, 101L, 102L, 103L), ticks)
            assertEquals(0, time.pendingTimers)
        } finally {
            scope.cancel()
            time.runCurrent()
        }
    }

    @Test
    fun stoppedLifecycleCancelsDelayAndResumeRefreshesBeforeWaiting() {
        val time = VirtualTime()
        val scope = CoroutineScope(time)
        val states = MutableStateFlow(Lifecycle.State.CREATED)
        val ticks = mutableListOf<Long>()
        try {
            scope.launch { runInviteCountdown(states, 110, { 100 + time.now / 1000 }, ticks::add) }
            time.advanceTo(2000)
            assertEquals(emptyList<Long>(), ticks)
            assertEquals(0, time.pendingTimers)
            states.value = Lifecycle.State.STARTED
            time.runCurrent()
            assertEquals(listOf(102L), ticks)
            assertEquals(1, time.pendingTimers)
            time.advanceTo(2500)
            states.value = Lifecycle.State.CREATED
            time.runCurrent()
            assertEquals(0, time.pendingTimers)
            time.advanceTo(60_000)
            assertEquals(listOf(102L), ticks)
            states.value = Lifecycle.State.STARTED
            time.runCurrent()
            assertEquals(listOf(102L, 160L), ticks)
            assertEquals(0, time.pendingTimers)
        } finally {
            scope.cancel()
            time.runCurrent()
        }
    }

    @Test
    fun missingOrExpiredInvitationNeverSchedulesDelay() {
        for (expiry in listOf(null, 0L, -1L, 99L, 100L)) {
            val time = VirtualTime()
            val scope = CoroutineScope(time)
            val states = MutableStateFlow(Lifecycle.State.RESUMED)
            val ticks = mutableListOf<Long>()
            try {
                scope.launch { runInviteCountdown(states, expiry, { 100 + time.now / 1000 }, ticks::add) }
                time.advanceTo(60_000)
                assertEquals("expiry=$expiry", listOf(100L), ticks)
                assertEquals("expiry=$expiry", 0, time.pendingTimers)
            } finally {
                scope.cancel()
                time.runCurrent()
            }
        }
    }

    @Test
    fun renewalReplacesExpiredCountdownAndDisposalCancelsItsTimer() {
        val time = VirtualTime()
        val scope = CoroutineScope(time)
        val states = MutableStateFlow(Lifecycle.State.STARTED)
        val ticks = mutableListOf<Long>()
        try {
            val old = scope.launch { runInviteCountdown(states, 101, { 100 + time.now / 1000 }, ticks::add) }
            time.advanceTo(2000)
            assertEquals(listOf(100L, 101L), ticks)
            assertEquals(0, time.pendingTimers)
            old.cancel()
            scope.launch { runInviteCountdown(states, 110, { 100 + time.now / 1000 }, ticks::add) }
            time.runCurrent()
            assertEquals(listOf(100L, 101L, 102L), ticks)
            assertEquals(1, time.pendingTimers)
            time.advanceTo(3000)
            assertEquals(listOf(100L, 101L, 102L, 103L), ticks)
            scope.cancel()
            time.runCurrent()
            assertEquals(0, time.pendingTimers)
            time.advanceTo(60_000)
            assertEquals(listOf(100L, 101L, 102L, 103L), ticks)
        } finally {
            scope.cancel()
            time.runCurrent()
        }
    }

    @Test
    fun resumeRefreshesWallClockWithoutWaitingForThePendingTick() {
        val time = VirtualTime()
        val scope = CoroutineScope(time)
        val states = MutableStateFlow(Lifecycle.State.STARTED)
        var wallClock = 100L
        val ticks = mutableListOf<Long>()
        try {
            scope.launch { runInviteCountdown(states, 110, { wallClock }, ticks::add) }
            time.runCurrent()
            time.advanceTo(500)
            wallClock = 120L
            states.value = Lifecycle.State.RESUMED
            time.runCurrent()
            assertEquals(listOf(100L, 120L), ticks)
            assertEquals(0, time.pendingTimers)
        } finally {
            scope.cancel()
            time.runCurrent()
        }
    }

    @Test
    fun stoppingAnActiveCountdownCancelsItsPendingDelay() {
        val time = VirtualTime()
        val scope = CoroutineScope(time)
        val states = MutableStateFlow(Lifecycle.State.STARTED)
        val ticks = mutableListOf<Long>()
        try {
            scope.launch { runInviteCountdown(states, 200, { 100 + time.now / 1000 }, ticks::add) }
            time.runCurrent()
            assertEquals(1, time.pendingTimers)
            states.value = Lifecycle.State.CREATED
            time.runCurrent()
            assertEquals(0, time.pendingTimers)
            time.advanceTo(60_000)
            assertEquals(listOf(100L), ticks)
            states.value = Lifecycle.State.RESUMED
            time.runCurrent()
            assertEquals(listOf(100L, 160L), ticks)
            assertEquals(1, time.pendingTimers)
            states.value = Lifecycle.State.DESTROYED
            time.runCurrent()
            assertEquals(0, time.pendingTimers)
        } finally {
            scope.cancel()
            time.runCurrent()
        }
    }

    /** A single-thread virtual dispatcher: real delay continuations, no wall-clock sleeps. */
    @OptIn(InternalCoroutinesApi::class)
    private class VirtualTime : CoroutineDispatcher(), Delay {
        private data class Task(val at: Long, val order: Long, val run: Runnable)
        private val queue = PriorityQueue(compareBy<Task> { it.at }.thenBy { it.order })
        private val timers = mutableSetOf<CancellableContinuation<Unit>>()
        private var order = 0L
        var now = 0L
            private set
        val pendingTimers: Int get() = timers.size

        override fun dispatch(context: CoroutineContext, block: Runnable) {
            queue.add(Task(now, order++, block))
        }

        override fun scheduleResumeAfterDelay(timeMillis: Long, continuation: CancellableContinuation<Unit>) {
            timers.add(continuation)
            val task = Task(now + timeMillis, order++, Runnable {
                timers.remove(continuation)
                continuation.resume(Unit)
            })
            queue.add(task)
            continuation.invokeOnCancellation {
                queue.remove(task)
                timers.remove(continuation)
            }
        }

        fun runCurrent() = advanceTo(now)

        fun advanceTo(target: Long) {
            require(target >= now)
            while (queue.isNotEmpty() && queue.peek().at <= target) {
                val task = queue.remove()
                now = task.at
                task.run.run()
            }
            now = target
        }
    }
}

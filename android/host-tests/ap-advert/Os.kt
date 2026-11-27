package android.os

class Looper
class HandlerThread(name: String) {
    val looper = Looper()
    fun start() {}
}

/** A virtual-clock queue: zero-delay posts still cross the callback boundary. */
class Handler(looper: Looper) {
    private data class Task(val due: Long, val runnable: Runnable)
    private val tasks = mutableListOf<Task>()
    private var now = 0L
    fun post(task: Runnable): Boolean = postDelayed(task, 0)
    fun postDelayed(task: Runnable, delay: Long): Boolean {
        tasks += Task(now + delay, task)
        return true
    }
    fun removeCallbacks(task: Runnable) { tasks.removeAll { it.runnable === task } }
    fun advanceBy(ms: Long) {
        val end = now + ms
        var steps = 0
        while (true) {
            val next = tasks.filter { it.due <= end }.minByOrNull { it.due } ?: break
            check(++steps < 1000) { "Unbounded callback loop" }
            tasks.remove(next)
            now = next.due
            next.runnable.run()
        }
        now = end
    }
    fun pendingAt(delay: Long): Int = tasks.count { it.due == now + delay }
    fun callbackAt(delay: Long): Runnable = tasks.single { it.due == now + delay }.runnable
}
object Build {
    object VERSION { const val SDK_INT = 36 }
    object VERSION_CODES { const val S = 31; const val UPSIDE_DOWN_CAKE = 34 }
}
object SystemClock { fun elapsedRealtime() = 0L }

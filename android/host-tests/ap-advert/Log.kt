package android.util

object Log {
    val messages = mutableListOf<String>()
    fun i(tag: String, message: String): Int { messages += message; return 0 }
    fun w(tag: String, message: String, error: Throwable? = null): Int { messages += message; return 0 }
}

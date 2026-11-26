package app.myco.core

class AppCoreClient {
    var reads = 0
    var secret = "01020304"
    var failRead = false
    // One-shot interleaving: mutate the real radio after a read has started,
    // before its captured result returns to the beacon. No sleeps or races.
    var duringRead: (() -> Unit)? = null
    val heard = mutableListOf<String>()
    fun nearbySecret(): String {
        reads++
        check(!failRead) { "test read failure" }
        val result = secret
        val callback = duringRead
        duringRead = null
        callback?.invoke()
        return result
    }
    fun dispatch(action: String) { heard.add(action) }
}

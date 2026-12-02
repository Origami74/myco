package app.myco

import org.json.JSONObject
import java.util.concurrent.atomic.AtomicInteger

/**
 * What an inbound shell frame is to NAP-WEBRTC, for routing it in
 * `NappletActivity`. Free of Android so it can be unit-tested.
 *
 * After the handshake most frames run side by side, but a session's
 * `send`/`sendBytes`/`close`/`admit` must reach Rust in the order the
 * napplet made them: a send overtaking the one before it, or the `close`
 * after it, is a reordered or lost message. Those take one serial lane
 * ([onLane]), and a send may skip the lane for the main-thread fast path
 * only while nothing is waiting on it — see [WebrtcOrder].
 *
 * `open` stays off the lane. It may wait minutes on a signer, and on the
 * lane it would stall every send of every other session behind it. Nothing
 * can be ordered against it anyway: the napplet has no session id until
 * its result arrives.
 */
internal enum class WebrtcFrame {
    /** Not a NAP-WEBRTC call. */
    OTHER,

    /** `webrtc.open`: runs beside other calls, never on the lane. */
    OPEN,

    /** A `send`/`sendBytes` small enough for the fast path. On the lane otherwise. */
    SEND,

    /** Any other `webrtc.*` call, or a send too big for the fast path. On the lane. */
    ORDERED,

    /**
     * Names `webrtc.` but too big to parse on the main thread; [resolve]d
     * off it. Counted as if on the lane until then, so no send overtakes it.
     */
    UNSURE;

    /** Whether frames of this kind hold back the fast path until answered. */
    val counted: Boolean get() = this == SEND || this == ORDERED || this == UNSURE

    /** Whether a resolved frame of this kind runs on the serial lane. */
    val onLane: Boolean get() = this == SEND || this == ORDERED

    companion object {
        /** A send's payload is at most 64 KiB; base64 and the envelope on top. */
        const val MAX_SEND_FRAME = 96 * 1024

        /**
         * Main thread. Cheap for every frame not naming `"webrtc.`; parses
         * only frames no bigger than a send can be. The shell serializes the
         * napplet's message with `JSON.stringify`, which never escapes ASCII,
         * so a NAP-WEBRTC call always carries the plain `"webrtc.` text.
         */
        fun classify(frame: String): WebrtcFrame {
            if (!frame.contains("\"webrtc.")) return OTHER
            if (frame.length > MAX_SEND_FRAME) return UNSURE
            return resolve(frame)
        }

        /** The kind, by parsing: never [UNSURE]. Off the main thread for big frames. */
        fun resolve(frame: String): WebrtcFrame {
            val type = napplet(frame)?.optString("type").orEmpty()
            return when {
                !type.startsWith("webrtc.") -> OTHER
                type == "webrtc.open" -> OPEN
                (type == "webrtc.send" || type == "webrtc.sendBytes") &&
                    frame.length <= MAX_SEND_FRAME -> SEND
                else -> ORDERED
            }
        }

        /** The session a `webrtc.close` names, or null for any other frame. */
        fun closedSession(frame: String): String? {
            if (!frame.contains("\"webrtc.close\"")) return null
            val message = napplet(frame) ?: return null
            if (message.optString("type") != "webrtc.close") return null
            return message.optString("sessionId").ifEmpty { null }
        }

        /** The napplet message inside a shell frame, or null. */
        private fun napplet(frame: String): JSONObject? =
            runCatching {
                val obj = JSONObject(frame)
                if (obj.optString("channel") != "napplet") null else obj.optJSONObject("message")
            }.getOrNull()
    }
}

/**
 * How many [WebrtcFrame.counted] frames are queued or running, and so
 * whether a send may take the fast path. Incremented on the main thread
 * only; decremented from anywhere.
 */
internal class WebrtcOrder(private val capacity: Int) {
    private val pending = AtomicInteger(0)

    /** Frames queued or running that a send must not overtake. */
    val waiting: Int get() = pending.get()

    /** Whether a frame of [kind] may be answered at once, on the main thread. */
    fun mayAnswerNow(kind: WebrtcFrame): Boolean = kind == WebrtcFrame.SEND && pending.get() == 0

    /**
     * Before queueing a frame of [kind]. False when the lane is full and the
     * frame must be dropped (the shim's own timeout answers the call); the
     * count is unchanged then. Pair every true with one [done].
     */
    fun enqueue(kind: WebrtcFrame): Boolean {
        if (!kind.counted) return true
        if (pending.incrementAndGet() > capacity) {
            pending.decrementAndGet()
            return false
        }
        return true
    }

    /** A frame of [kind] passed to [enqueue] is answered, dropped, or left the lane. */
    fun done(kind: WebrtcFrame) {
        if (kind.counted) pending.decrementAndGet()
    }
}

/**
 * The window's open WebRTC sessions, read off the runtime's frames and the
 * napplet's own `close` calls. Keeps low-latency Wi-Fi to the time a call is
 * actually up. Thread-safe.
 */
internal class WebrtcSessions {
    private val open = HashSet<String>()

    /**
     * Sessions that closed, newest last, so a late event for one (a message
     * already on its way when the napplet closed it) does not open it again.
     * Only an open result opens a session after it closed; the runtime never
     * reuses an id, so none does.
     */
    private val gone = LinkedHashSet<String>()

    /** Whether any session is open. */
    @Synchronized
    fun any(): Boolean = open.isNotEmpty()

    /**
     * Note one runtime frame. Returns whether the set changed. Cheap for
     * frames that cannot change it: only an open result or an event saying
     * a session closed is parsed whole, besides the first event of a session.
     */
    @Synchronized
    fun observe(frame: String): Boolean {
        val result = frame.contains("\"webrtc.open.result\"")
        val event = !result && frame.contains("\"webrtc.event\"")
        if (!result && !event) return false
        // Every event but a closing one names a session that is open, or one
        // already closed. Parsing each message a game sends would be most of
        // its cost, so an event is read whole only when it may close, or its
        // session is new to us.
        if (event && !frame.contains("closed") &&
            (open.any { frame.contains("\"$it\"") } || gone.any { frame.contains("\"$it\"") })
        ) return false
        val message = runCatching {
            val obj = JSONObject(frame)
            if (obj.optString("channel") != "napplet") null else obj.optJSONObject("message")
        }.getOrNull() ?: return false
        if (result) {
            if (message.optString("type") != "webrtc.open.result" || message.has("error")) return false
            val id = message.optJSONObject("session")?.optString("id").orEmpty()
            if (id.isEmpty()) return false
            gone.remove(id)
            return open.add(id)
        }
        if (message.optString("type") != "webrtc.event") return false
        val e = message.optJSONObject("event") ?: return false
        val id = e.optString("sessionId").ifEmpty { return false }
        val closing = e.optString("type") == "closed" ||
            (e.optString("type") == "state" && e.optString("state") == "closed")
        return when {
            closing -> close(id)
            id in gone -> false
            else -> open.add(id)
        }
    }

    /** The napplet closed [id] itself; the runtime says nothing more about it. */
    @Synchronized
    fun closed(id: String): Boolean = close(id)

    private fun close(id: String): Boolean {
        gone.remove(id)
        gone.add(id)
        while (gone.size > GONE_KEPT) gone.remove(gone.first())
        return open.remove(id)
    }

    private companion object {
        /** Closed sessions remembered: more than a window opens at once. */
        const val GONE_KEPT = 64
    }
}

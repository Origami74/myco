package app.myco

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * How a napplet window routes NAP-WEBRTC frames: which go on the serial lane,
 * when a send may skip it, and which sessions keep low-latency Wi-Fi on.
 */
class WebrtcFramesTest {
    private fun call(type: String, extra: String = "") =
        """{"channel":"napplet","message":{"type":"$type","id":"1"$extra}}"""

    private fun push(message: String) = """{"channel":"napplet","message":$message}"""

    private fun event(body: String) = push("""{"type":"webrtc.event","event":$body}""")

    @Test
    fun frames_are_classified_by_their_type() {
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.classify(call("relay.query")))
        assertEquals(WebrtcFrame.OPEN, WebrtcFrame.classify(call("webrtc.open")))
        assertEquals(WebrtcFrame.SEND, WebrtcFrame.classify(call("webrtc.send", ""","sessionId":"s","payload":"hi"""")))
        assertEquals(WebrtcFrame.SEND, WebrtcFrame.classify(call("webrtc.sendBytes", ""","sessionId":"s","bytes":"AA=="""")))
        assertEquals(WebrtcFrame.ORDERED, WebrtcFrame.classify(call("webrtc.close", ""","sessionId":"s"""")))
        assertEquals(WebrtcFrame.ORDERED, WebrtcFrame.classify(call("webrtc.admit", ""","sessionId":"s"""")))
        assertEquals(WebrtcFrame.ORDERED, WebrtcFrame.classify(call("webrtc.somethingNew")))
    }

    @Test
    fun a_frame_only_mentioning_webrtc_is_not_webrtc() {
        val publish = call("relay.publish", ""","content":"\"webrtc.send\" is a type"""")
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.classify(publish))
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.classify("""{"channel":"shell","message":{"type":"webrtc.send"}}"""))
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.classify("not json \"webrtc."))
    }

    @Test
    fun a_big_frame_is_unsure_until_resolved_off_the_main_thread() {
        val big = "x".repeat(WebrtcFrame.MAX_SEND_FRAME)
        val send = call("webrtc.send", ""","sessionId":"s","payload":"$big"""")
        assertEquals(WebrtcFrame.UNSURE, WebrtcFrame.classify(send))
        // Too big for the fast path, but still on the lane, in order.
        assertEquals(WebrtcFrame.ORDERED, WebrtcFrame.resolve(send))
        val publish = call("relay.publish", ""","content":"a webrtc. $big"""")
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.classify(publish))
        val mention = call("relay.publish", ""","content":"\"webrtc. $big"""")
        assertEquals(WebrtcFrame.UNSURE, WebrtcFrame.classify(mention))
        assertEquals(WebrtcFrame.OTHER, WebrtcFrame.resolve(mention))
        assertEquals(WebrtcFrame.OPEN, WebrtcFrame.resolve(call("webrtc.open", ""","room":"$big"""")))
    }

    @Test
    fun lane_membership_and_counting() {
        assertTrue(WebrtcFrame.SEND.onLane)
        assertTrue(WebrtcFrame.ORDERED.onLane)
        assertFalse(WebrtcFrame.OPEN.onLane)
        assertFalse(WebrtcFrame.OTHER.onLane)
        assertTrue(WebrtcFrame.UNSURE.counted)
        assertFalse(WebrtcFrame.OPEN.counted)
        assertFalse(WebrtcFrame.OTHER.counted)
    }

    @Test
    fun a_send_skips_the_lane_only_while_it_is_empty() {
        val order = WebrtcOrder(capacity = 4)
        assertTrue(order.mayAnswerNow(WebrtcFrame.SEND))
        assertFalse(order.mayAnswerNow(WebrtcFrame.ORDERED))
        assertFalse(order.mayAnswerNow(WebrtcFrame.OPEN))

        // A queued close holds back a later send.
        assertTrue(order.enqueue(WebrtcFrame.ORDERED))
        assertFalse(order.mayAnswerNow(WebrtcFrame.SEND))
        order.done(WebrtcFrame.ORDERED)
        assertTrue(order.mayAnswerNow(WebrtcFrame.SEND))

        // So does a big frame not yet sorted.
        assertTrue(order.enqueue(WebrtcFrame.UNSURE))
        assertFalse(order.mayAnswerNow(WebrtcFrame.SEND))
        order.done(WebrtcFrame.UNSURE)

        // Opens and other calls hold back nothing.
        assertTrue(order.enqueue(WebrtcFrame.OPEN))
        assertTrue(order.enqueue(WebrtcFrame.OTHER))
        assertEquals(0, order.waiting)
        assertTrue(order.mayAnswerNow(WebrtcFrame.SEND))
        order.done(WebrtcFrame.OPEN)
        order.done(WebrtcFrame.OTHER)
        assertEquals(0, order.waiting)
    }

    @Test
    fun a_full_lane_refuses_without_counting() {
        val order = WebrtcOrder(capacity = 2)
        assertTrue(order.enqueue(WebrtcFrame.SEND))
        assertTrue(order.enqueue(WebrtcFrame.SEND))
        assertFalse(order.enqueue(WebrtcFrame.ORDERED))
        assertEquals(2, order.waiting)
        assertTrue(order.enqueue(WebrtcFrame.OPEN))
        order.done(WebrtcFrame.SEND)
        assertTrue(order.enqueue(WebrtcFrame.ORDERED))
    }

    @Test
    fun close_names_its_session() {
        assertEquals("s1", WebrtcFrame.closedSession(call("webrtc.close", ""","sessionId":"s1"""")))
        assertNull(WebrtcFrame.closedSession(call("webrtc.send", ""","sessionId":"s1"""")))
        assertNull(WebrtcFrame.closedSession(call("webrtc.close")))
    }

    @Test
    fun sessions_open_on_a_result_and_close_on_events_or_the_napplet() {
        val s = WebrtcSessions()
        assertFalse(s.any())
        assertFalse(s.observe(push("""{"type":"relay.event","id":"x"}""")))
        assertFalse(s.observe(push("""{"type":"webrtc.open.result","id":"1","error":"policy denied"}""")))
        assertFalse(s.any())

        assertTrue(s.observe(push("""{"type":"webrtc.open.result","id":"1","session":{"id":"webrtc-1","state":"connecting"}}""")))
        assertTrue(s.any())
        // Messages of an open session change nothing.
        assertFalse(s.observe(event("""{"type":"message","sessionId":"webrtc-1","from":"ab","payload":1}""")))

        assertTrue(s.observe(event("""{"type":"state","sessionId":"webrtc-1","state":"closed"}""")))
        assertFalse(s.any())
        assertFalse(s.observe(event("""{"type":"closed","sessionId":"webrtc-1"}""")))

        // An event of a session not seen yet opens it; the napplet's close ends it.
        assertTrue(s.observe(event("""{"type":"state","sessionId":"webrtc-2","state":"open"}""")))
        assertTrue(s.any())
        assertTrue(s.closed("webrtc-2"))
        assertFalse(s.any())
        assertFalse(s.closed("webrtc-2"))
    }

    @Test
    fun a_message_saying_closed_does_not_close_its_session() {
        val s = WebrtcSessions()
        s.observe(push("""{"type":"webrtc.open.result","id":"1","session":{"id":"webrtc-1"}}"""))
        assertFalse(s.observe(event("""{"type":"message","sessionId":"webrtc-1","payload":"closed"}""")))
        assertTrue(s.any())
        assertTrue(s.observe(event("""{"type":"closed","sessionId":"webrtc-1","reason":"bye"}""")))
        assertFalse(s.any())
    }

    @Test
    fun a_late_event_does_not_reopen_a_session_the_napplet_closed() {
        val s = WebrtcSessions()
        s.observe(push("""{"type":"webrtc.open.result","id":"1","session":{"id":"webrtc-1"}}"""))
        assertTrue(s.closed("webrtc-1"))
        // Already on its way when the napplet closed the session.
        assertFalse(s.observe(event("""{"type":"message","sessionId":"webrtc-1","from":"ab","payload":1}""")))
        assertFalse(s.observe(event("""{"type":"state","sessionId":"webrtc-1","state":"open"}""")))
        assertFalse(s.any())
        // The same after the runtime said it closed.
        s.observe(push("""{"type":"webrtc.open.result","id":"2","session":{"id":"webrtc-2"}}"""))
        assertTrue(s.observe(event("""{"type":"closed","sessionId":"webrtc-2"}""")))
        assertFalse(s.observe(event("""{"type":"message","sessionId":"webrtc-2","payload":1}""")))
        assertFalse(s.any())
        // A new session still opens.
        assertTrue(s.observe(push("""{"type":"webrtc.open.result","id":"3","session":{"id":"webrtc-3"}}""")))
        assertTrue(s.any())
    }
}

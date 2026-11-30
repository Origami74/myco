package app.myco

import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ViewGroup
import android.content.ActivityNotFoundException
import android.webkit.RenderProcessGoneDetail
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import android.webkit.WebViewRenderProcess
import android.webkit.WebViewRenderProcessClient
import android.widget.FrameLayout
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.addCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.enableEdgeToEdge
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.ComposeView
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext
import org.json.JSONObject
import app.myco.core.AppCoreClient
import app.myco.core.MycoCore
import app.myco.core.NappletOpen
import app.myco.core.NappletReview
import app.myco.core.NativeActions
import app.myco.ui.screens.NappletReviewSheet
import app.myco.ui.screens.nappletLaunchTarget
import app.myco.ui.theme.MycoTheme
import java.io.ByteArrayInputStream

/**
 * Hosts one napplet: a chrome-less WebView running the **shell**, which in turn
 * runs the napplet in a sandboxed iframe.
 *
 * A separate Activity from [NsiteActivity] on purpose. The two share a look, not
 * a codebase: their intent contracts, request interception, navigation policy,
 * lifecycle and trust boundaries all differ, and merging them would put
 * capability plumbing inside the class that renders untrusted nsite documents.
 * What is genuinely shared is chrome-less task plumbing, and that is
 * [ChromelessChrome] — a helper, not a base class, so nsite semantics cannot
 * arrive here by inheritance.
 *
 * ## What runs where
 *
 * ```text
 *   WebView  ->  the shell page at <label>.napplet.localhost   (ours, trusted)
 *                  └─ iframe sandbox="allow-scripts", srcdoc   (the napplet, untrusted)
 * ```
 *
 * The napplet is never the WebView's top-level document. Loaded that way it
 * would *be* the shell origin — with the shell's storage, inside the origin the
 * capability channel is scoped to. Its only home is the opaque origin the
 * sandboxed iframe gives it.
 *
 * ## The capability channel
 *
 * `addWebMessageListener`, registered against this window's shell origin alone
 * and never a wildcard. The napplet's iframe has an opaque origin, so it matches
 * no rule and never receives the injected object. `addJavascriptInterface` is
 * not used and must not be: its object lands in *every* frame with JavaScript
 * enabled, including the napplet's, which would hand the sandboxed napplet the
 * bridge and make the whole capability seam decorative.
 *
 * Verification, policy and every capability live in Rust. This class is a pipe.
 *
 * ## Host commands (NAP-LINK)
 *
 * Two runtime frames are addressed to this window rather than the shell:
 * `open-external` (a web link the napplet asked to open — handed to the
 * browser, after a one-tap confirmation unless the user touched the napplet in
 * the last few seconds) and `review-napplet` (a napplet the napplet pointed at
 * — fetched for review with the same `FetchNapplet` a scanned code uses, and
 * Myco's install review drawn **over** this window, so the user keeps their
 * place). Nothing here installs: the review sheet's "Add" is the user's
 * answer, exactly as on the Apps screen.
 *
 * ## Intents (NAP-INTENT)
 *
 * Three more frames come from another napplet opening one by role. The
 * resolution is Rust's; this window only carries it out:
 *
 * - `choose-intent-handler` — the "open with…" sheet over this window, with
 *   an "Always use this" box. The answer goes back through the reducer;
 *   closing it tells the caller "user cancelled".
 * - `open-napplet` — start (or bring forward) the handler's own window with a
 *   delivery token. That window hands the token to Rust with its session —
 *   at open, or in [onNewIntent] when its task already existed — and Rust
 *   delivers the payload once the handler listens. An app a request
 *   recommended and the user then added from a review gets its token on
 *   that review instead (`NappletReview.intentToken`): the sheet's Open
 *   passes it, so nothing opens without that tap.
 * - `open-nsite` — Myco's own handler for the `nsite` role: follow the same
 *   `myco://app/<host>` path a deep link takes.
 *
 * Opening another window steals focus, so it is gated like a web link: a
 * touch on this window (or an answer on the chooser) in the last few seconds
 * vouches for it; otherwise the user confirms first.
 *
 * ## Files (NAP-FS)
 *
 * `pick-file` puts the system file picker up — open one, open several, or
 * choose where to save — gated like a web link (a recent touch, else a
 * one-tap ask). What the user picks is opened through the ContentResolver
 * and handed to Rust as file descriptors ([FilePicks.open]); Rust reads and
 * writes them by offset and closes them with the session. A cancel says so.
 *
 * ## An update that asks for more
 *
 * When the version this window opens declares a capability the user never
 * reviewed, the open withholds it and hands back an update review. The sheet
 * is drawn here, over the app it is about — not queued on the Apps screen,
 * where nobody was looking and where it held up the app's own links. "Allow"
 * records the answer and the window relaunches with the new grants; "Not now"
 * leaves the app running without them, and the next open asks again.
 *
 * ## Updates while open
 *
 * The window runs the version it opened for as long as it lives. When it comes
 * back to the foreground after an update moved the served version on, it
 * offers a restart — once per version, see [RestartPrompt].
 */
class NappletActivity : ComponentActivity() {
    private lateinit var client: AppCoreClient
    private lateinit var webView: WebView
    private lateinit var root: FrameLayout

    /**
     * The per-window session id Rust keyed this napplet's session by.
     *
     * Written by the opener off the main thread and read by [onDestroy] on it,
     * both under [sessionLock] together with [windowGone]: exactly one of the
     * two sides sees the other's mark and closes the session. See [onCreate].
     */
    private var sessionId: String = ""

    /**
     * The page waiting on a file picker, if any. WebView asks the app to show
     * one for an `<input type="file">`; without [WebChromeClient.onShowFileChooser]
     * the button does nothing. What the user picks goes to this window only,
     * the way a browser hands a picked file to the page that asked.
     */
    private var pendingFiles: ValueCallback<Array<Uri>>? = null

    private val pickFiles = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        pendingFiles?.onReceiveValue(WebChromeClient.FileChooserParams.parseResult(result.resultCode, result.data))
        pendingFiles = null
    }

    /** Set by [onDestroy]; a session opened after this is closed by its opener. */
    private var windowGone = false
    private val sessionLock = Any()

    /**
     * This window's shell origin — the only origin the channel is scoped to.
     * Empty until the open lands. Volatile: WebView's IO thread reads it in
     * `shouldInterceptRequest`.
     */
    @Volatile
    private var shellHost: String = ""

    /** Whether the shell page asked for the status-bar region. See [ChromelessChrome]. */
    private var pageOptedIntoFullHeight = false

    /**
     * The channel back into the shell, kept between messages.
     *
     * `addWebMessageListener` hands one of these to every inbound message and
     * it stays usable afterwards, which is what lets the runtime speak first —
     * a subscription delivering an event nobody asked for at that moment.
     */
    private var replyChannel: androidx.webkit.JavaScriptReplyProxy? = null


    /**
     * Keeps Wi-Fi out of power save while this window is on screen and its
     * napplet has a WebRTC session open. Asleep between beacons, the radio
     * adds up to ~100 ms to each packet of a game's steady trickle. Held only
     * while both are true; see [syncLowLatency].
     */
    private val lowLatency by lazy { LowLatencyWifi(applicationContext) }

    /** This window's open WebRTC sessions; see [syncLowLatency]. */
    private val webrtcSessions = WebrtcSessions()

    /** Between onResume and onPause. Main thread only. */
    private var onScreen = false

    /** Take or give back [lowLatency] to match the window and its sessions. Main thread. */
    private fun syncLowLatency() {
        if (onScreen && !isDestroyed && webrtcSessions.any()) lowLatency.want() else lowLatency.release()
    }

    /** Drains runtime-initiated frames while the window is open. */
    private var drainJob: kotlinx.coroutines.Job? = null
    /**
     * Frames from the shell, in arrival order, consumed off the main thread.
     *
     * Bounded. [inFlight] bounds how many calls hold an FFI thread at once;
     * this bounds how much a napplet can queue behind them. A page looping
     * `postMessage` faster than the runtime answers used to grow this without
     * limit until the process died; now the frame past the cap is dropped
     * and logged, and the shim's own per-call timeout answers the call.
     */
    private val inbound = kotlinx.coroutines.channels.Channel<Inbound>(INBOUND_CAPACITY)

    /**
     * NAP-WEBRTC frames queued or running on the WebRTC lane; a send takes
     * the main-thread fast path only while there are none. See [WebrtcFrame].
     */
    private val webrtcOrder = WebrtcOrder(WEBRTC_QUEUE)
    private var frameJob: kotlinx.coroutines.Job? = null

    /**
     * Drive one frame through the runtime and post its replies to the shell.
     * Returns true when a reply was `shell.init` — the handshake has answered
     * and later frames may overlap.
     */
    private suspend fun relay(frame: String, awaitingInit: Boolean = false): Boolean {
        val replies = runCatching { client.nappletFrame(sessionId, frame) }.getOrDefault(emptyList())
        // Sorted here, off the main thread: a reply can be a picture as
        // megabytes of base64, and parsing that on the main thread froze the
        // window for as long as a feed was loading pictures.
        val sorted = replies.map { it to sortFrame(it, awaitingInit) }
        withContext(Dispatchers.Main) {
            for ((reply, kind) in sorted) {
                if (kind is Outbound.Host) hostCommand(kind.obj) else replyChannel?.postMessage(reply)
            }
        }
        return sorted.any { it.second == Outbound.Init }
    }

    /**
     * At most this many capability calls in flight per window. Each one holds a
     * background thread in the FFI for as long as its relays take to answer, and
     * a napplet that fires a hundred queries at dead relays would otherwise pin
     * the whole IO pool and stall the rest of the app behind it.
     */
    private val inFlight = Semaphore(MAX_IN_FLIGHT)

    /**
     * `resource.*` calls have slots of their own. A feed asks for a picture
     * per card, each of which may wait on a slow server; sharing [inFlight]
     * would let a screenful of pictures hold every slot and leave the
     * queries and publishes behind them waiting.
     */
    private val resourceInFlight = Semaphore(MAX_RESOURCES_IN_FLIGHT)

    /** The install review drawn over this window, mirrored from app state. */
    private var review by mutableStateOf<NappletReview?>(null)

    /**
     * The review of what this version asks for beyond what was reviewed, from
     * this window's own open. Held here, not in app state: it is about this
     * window's app and is answered over it.
     */
    private var updateReview by mutableStateOf<NappletReview?>(null)

    /** The pointer this window opened, for answering [updateReview]. */
    private var openedPointer: String = ""

    /** A web link waiting on the user's tap, when no recent touch vouched for it. */
    private var pendingExternal by mutableStateOf<Uri?>(null)

    /** An "open with…" question from a NAP-INTENT invoke, while it is up. */
    private var chooser by mutableStateOf<IntentChooser?>(null)

    /** Another app this napplet asked to open, waiting on the user's confirmation. */
    private var pendingOpen by mutableStateOf<IntentOpen?>(null)

    /** A NAP-FS pick waiting on the user's say-so, when no recent touch vouched for it. */
    private var pendingPick by mutableStateOf<FilePick?>(null)

    /** The napplet reached for Nearby with the mesh off: offer to turn it on. */
    private var meshOffAsk by mutableStateOf(false)

    /** The NAP-FS pick whose system picker is up. Main thread only. */
    private var activePick: FilePick? = null

    /**
     * The system file picker. One launcher for all three NAP-FS picks: the
     * intent is built per pick ([FilePicks.intentFor]), since a save's type
     * and name differ every time. Registered at construction, as Android
     * requires.
     */
    private val pickLauncher = registerForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult(),
    ) { result -> onPicked(result.resultCode, result.data) }

    /**
     * NAP-INTENT tokens that reached this window before its session existed
     * (an [onNewIntent] during the splash). Bound once the open lands. Main
     * thread only.
     */
    private val tokensBeforeOpen = mutableListOf<String>()

    /** Mirrors `state.nappletReview` into [review] while one is up. */
    private var reviewWatch: kotlinx.coroutines.Job? = null

    /** When the user last lifted a finger off this window. See [openLink]. */
    private var lastTouchAt = 0L

    /**
     * The newer version this window is offering to restart onto, while the
     * offer is on screen. See [offerRestartIfUpdated].
     */
    private var updatedTo by mutableStateOf<String?>(null)

    /** The name the restart offer calls this napplet by. */
    private var appTitle: String = ""

    /** Whether the window has left the foreground since it was last shown. */
    private var wasStopped = false

    private val onTv by lazy {
        packageManager.hasSystemFeature(android.content.pm.PackageManager.FEATURE_LEANBACK)
    }

    /** A browser document can keep focus while its Android window is covered. */
    private var gamepadResumed = false

    private fun syncGamepadFocus() {
        if (!::webView.isInitialized) return
        val active = gamepadResumed && hasWindowFocus()
        webView.evaluateJavascript(
            "window.dispatchEvent(new CustomEvent('myco-host-focus', {detail: $active}))",
            null,
        )
    }

    override fun onResume() {
        super.onResume()
        gamepadResumed = true
        syncGamepadFocus()
        onScreen = true
        syncLowLatency()
    }

    override fun onPause() {
        onScreen = false
        syncLowLatency()
        gamepadResumed = false
        syncGamepadFocus()
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        syncGamepadFocus()
    }

    private val restartPrompt by lazy { RestartPrompt.persisted(applicationContext) }

    override fun onStop() {
        super.onStop()
        wasStopped = true
        // A TV has no task manager to put a backgrounded app to sleep, so a
        // napplet left there would keep playing (a game's music, its loop).
        // Pausing the WebView marks the page hidden and stops its frames; the
        // napplet sees `visibilitychange` and can suspend itself. Phones keep
        // the session running on purpose (napplet-runtime.md §5.5).
        if (onTv && ::webView.isInitialized) webView.onPause()
    }

    override fun onStart() {
        super.onStart()
        if (onTv && ::webView.isInitialized) webView.onResume()
        if (wasStopped) {
            wasStopped = false
            offerRestartIfUpdated()
        }
    }

    /**
     * Back in the foreground — re-opened from Apps, from Recents, or by a
     * link — after an update moved this napplet past the version the window
     * opened: offer a restart, once per version. The window kept its session
     * on purpose (napplet-runtime.md §7.2); this is how the user reaches the
     * new one without hunting for the task in Recents.
     *
     * Never on a fresh open — that one is current by construction — and never
     * over the review sheet or a link confirmation: the next return asks
     * again, because nothing was shown.
     *
     * "I'll restart later" holds only until the next configuration change the
     * manifest does not absorb (a rotation): that already recreates the window,
     * which opens the version now served.
     */
    private fun offerRestartIfUpdated() {
        val id = synchronized(sessionLock) { sessionId }
        val napplet = shellHost
        // Both are set by the opener; until then (the splash) there is no
        // session to ask about, and no key to record an answer under.
        if (id.isEmpty() || napplet.isEmpty() || updatedTo != null) return
        lifecycleScope.launch {
            val newer = withContext(Dispatchers.IO) {
                val newer = runCatching { client.nappletNewerVersion(id) }.getOrNull()
                newer.takeIf { restartPrompt.shouldAsk(napplet, it) }
            } ?: return@launch
            if (sheetUp()) return@launch
            restartPrompt.markAsked(napplet, newer)
            updatedTo = newer
        }
    }

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        if (ev.actionMasked == MotionEvent.ACTION_UP) lastTouchAt = SystemClock.uptimeMillis()
        return super.dispatchTouchEvent(ev)
    }

    /**
     * A runtime frame addressed to this window rather than the shell. Returns
     * true when [frame] was one and has been handled; main thread.
     */
    private fun hostCommand(obj: JSONObject) {
        when (obj.optString("channel")) {
            "open-external" -> openLink(obj.optString("url"))
            "review-napplet" -> reviewNapplet(obj.optString("pointer"))
            "open-napplet" -> openIntentTarget(
                IntentOpen(
                    title = obj.optString("title").ifEmpty { "another app" },
                    pointer = obj.optString("pointer"),
                    token = obj.optString("token"),
                    nsiteHost = "",
                ),
            )
            "open-nsite" -> openIntentTarget(
                IntentOpen(title = "this site in Myco", pointer = "", token = "", nsiteHost = obj.optString("host")),
            )
            "choose-intent-handler" -> chooser = IntentChooser.parse(obj)
            "pick-file" -> FilePick.parse(obj)?.let(::askToPick)
            "mesh-off" -> meshOffAsk = true
        }
    }

    /**
     * NAP-FS: show the system picker now if the user just touched this
     * window, else ask first — a napplet's `postMessage` carries no gesture,
     * and a picker takes the screen. Rust allows one pick per window at a
     * time, so a second never arrives while one is up.
     */
    private fun askToPick(pick: FilePick) {
        if (recentGesture()) launchPick(pick) else pendingPick = pick
    }

    private fun launchPick(pick: FilePick) {
        activePick = pick
        val launched = runCatching { pickLauncher.launch(FilePicks.intentFor(pick)) }
        if (launched.isFailure) {
            // No documents UI on this phone: say so rather than leave the
            // napplet waiting.
            Log.w(TAG, "no file picker to show", launched.exceptionOrNull())
            activePick = null
            answerPick(pick, IntArray(0), FilePicks.failed("io-error"))
        }
    }

    /** The picker came back: open what was chosen, off the main thread, and hand it to Rust. */
    private fun onPicked(resultCode: Int, data: Intent?) {
        // A window recreated while its picker was up: that pick belonged to
        // the session before, which is gone. Nothing was opened.
        val pick = activePick ?: return
        activePick = null
        val uris = if (resultCode == RESULT_OK) FilePicks.urisOf(data) else emptyList()
        lifecycleScope.launch(Dispatchers.IO) {
            val (fds, meta) = FilePicks.open(contentResolver, uris, pick)
            answerPick(pick, fds, meta)
        }
    }

    /** Hand a pick's answer to Rust, which owns [fds] from here on. */
    private fun answerPick(pick: FilePick, fds: IntArray, meta: String) {
        val id = synchronized(sessionLock) { sessionId }
        lifecycleScope.launch(Dispatchers.IO) {
            runCatching { client.nappletFsPicked(id, pick.token, fds, meta) }
        }
    }

    /** Whether a touch (or a chooser answer) in the last few seconds vouches for a navigation. */
    private fun recentGesture(): Boolean = SystemClock.uptimeMillis() - lastTouchAt <= GESTURE_WINDOW_MS

    /**
     * NAP-INTENT resolved to [target]: open it now if the user just touched
     * this window, else ask first. A napplet's `postMessage` carries no
     * gesture, and opening a window takes the screen away from this one.
     */
    private fun openIntentTarget(target: IntentOpen) {
        if (target.pointer.isEmpty() && target.nsiteHost.isEmpty()) return
        if (recentGesture()) launchIntentTarget(target) else pendingOpen = target
    }

    private fun launchIntentTarget(target: IntentOpen) {
        if (target.nsiteHost.isNotEmpty()) {
            // Myco's own nsite path: MainActivity follows `myco://app/<host>`
            // exactly as it follows a deep link — opening the site if it is
            // here, fetching it if not.
            startActivity(
                Intent(this, MainActivity::class.java).apply {
                    action = Intent.ACTION_VIEW
                    data = Uri.parse(app.myco.share.MycoLink.buildAppLink(target.nsiteHost, "/"))
                },
            )
            return
        }
        startActivity(intent(this, target.pointer, target.title, target.token))
    }

    /** The user declined to open [target]; a napplet handler's caller hears "user cancelled". */
    private fun declineIntentTarget(target: IntentOpen) {
        if (target.token.isNotEmpty()) act(NativeActions.cancelIntent(target.token))
    }

    /**
     * This window's task was brought forward — the Apps grid, a shortcut, or a
     * NAP-INTENT handing this napplet a payload. Only the last carries
     * anything: a delivery token, bound to this window's session so the
     * payload arrives without the napplet being restarted.
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val token = intent.getStringExtra(EXTRA_INTENT_TOKEN).orEmpty()
        if (token.isEmpty()) return
        val id = synchronized(sessionLock) { sessionId }
        if (id.isEmpty()) {
            tokensBeforeOpen.add(token)
            return
        }
        bindTokens(id, listOf(token))
    }

    private fun bindTokens(id: String, tokens: List<String>) {
        if (tokens.isEmpty()) return
        lifecycleScope.launch(Dispatchers.IO) {
            for (token in tokens) {
                val bound = runCatching { client.nappletBindIntent(id, token) }.getOrDefault(false)
                if (!bound) Log.i(TAG, "intent token not bound (expired, or for another app)")
            }
        }
    }

    /**
     * NAP-LINK to the web. Rust already classified it; the scheme is checked
     * again because this is where the intent is fired. A napplet's
     * `postMessage` carries no user gesture, so a touch on this window in the
     * last few seconds stands in for one — otherwise the user is asked once.
     * The napplet's `label` never reaches here: the dialog shows the real host.
     */
    private fun openLink(url: String) {
        val uri = Uri.parse(url)
        val scheme = uri.scheme?.lowercase()
        if (scheme != "https" && scheme != "http") return
        if (SystemClock.uptimeMillis() - lastTouchAt <= GESTURE_WINDOW_MS) {
            ExternalNavigation.openExternally(this, uri, TAG)
        } else {
            pendingExternal = uri
        }
    }

    /**
     * NAP-LINK to another napplet: the same fetch-for-review a scanned code
     * starts, with the sheet drawn over this window. Never an install.
     */
    private fun reviewNapplet(pointer: String) {
        if (pointer.isEmpty()) return
        act(NativeActions.fetchNapplet(pointer))
        watchReview()
    }

    /** Dispatch off the main thread: a reducer call takes the runtime lock. */
    private fun act(action: JSONObject) {
        lifecycleScope.launch(Dispatchers.IO) { runCatching { client.dispatch(action) } }
    }

    /**
     * "Open" on a review this window added: close the review and start the
     * new napplet in its own window, exactly as the Apps grid would — its own
     * task, keyed on its pointer — leaving this one running behind it.
     */
    private fun openAdded(added: NappletReview) {
        lifecycleScope.launch {
            val library = withContext(Dispatchers.IO) {
                runCatching { client.dispatch(NativeActions.dismissNappletReview()) }
                runCatching { client.state().library }.getOrDefault(emptyList())
            }
            val (pointer, title) = nappletLaunchTarget(added, library)
            // A NAP-INTENT payload waiting for this app, if a request
            // recommended it: delivered once it opens.
            startActivity(intent(this@NappletActivity, pointer, title, added.intentToken))
        }
    }

    /**
     * Mirror the review slot into [review] until it empties — dismissed, or
     * never filled (the fetch refused the pointer outright is still a review,
     * with an error; an empty slot for this long means another surface already
     * answered it). A landed install does not empty it: the sheet turns
     * "added" and offers Open until the user closes it.
     */
    private fun watchReview() {
        reviewWatch?.cancel()
        reviewWatch = lifecycleScope.launch {
            val started = SystemClock.uptimeMillis()
            var seen = false
            while (isActive) {
                val current = withContext(Dispatchers.IO) {
                    runCatching { client.state().nappletReview }.getOrNull()
                }
                review = current
                if (current != null) {
                    seen = true
                } else if (seen || SystemClock.uptimeMillis() - started > REVIEW_APPEAR_MS) {
                    break
                }
                delay(REVIEW_POLL_MS)
            }
        }
    }

    /** Whether a sheet or dialog of this window is on screen over the napplet. */
    private fun sheetUp(): Boolean =
        review != null || updateReview != null || pendingExternal != null || updatedTo != null ||
            chooser != null || pendingOpen != null || pendingPick != null

    /** The review sheets and the link confirmation, over the WebView. */
    private fun overlay(): ComposeView = ComposeView(this).apply {
        setContent {
            MycoTheme {
                // The app's own update review first: it opened with the app,
                // and answering it relaunches the window.
                val update = updateReview
                if (update != null && review == null) {
                    NappletReviewSheet(
                        review = update,
                        onInstall = { granted ->
                            updateReview = null
                            // The core relaunches this window once the
                            // grants are recorded (a `relaunch` frame).
                            act(NativeActions.acceptNappletUpdate(openedPointer, granted))
                        },
                        onRetry = { updateReview = null },
                        onOpen = { updateReview = null },
                        onDismiss = { updateReview = null },
                    )
                }
                review?.let { r ->
                    NappletReviewSheet(
                        review = r,
                        onInstall = { granted ->
                            act(NativeActions.installNapplet(r.pointer, granted))
                            watchReview()
                        },
                        onRetry = {
                            act(NativeActions.fetchNapplet(r.pointer))
                            watchReview()
                        },
                        onOpen = {
                            reviewWatch?.cancel()
                            review = null
                            openAdded(r)
                        },
                        onDismiss = {
                            reviewWatch?.cancel()
                            review = null
                            act(NativeActions.dismissNappletReview())
                        },
                    )
                }
                if (review == null && updateReview == null && pendingExternal == null && updatedTo != null) {
                    AlertDialog(
                        onDismissRequest = { updatedTo = null },
                        title = { Text("$appTitle was updated") },
                        text = { Text("Restart it to use the new version.") },
                        confirmButton = {
                            TextButton(onClick = {
                                updatedTo = null
                                // The grant-change relaunch: a new session,
                                // which opens the version now served.
                                recreate()
                            }) { Text("Restart") }
                        },
                        dismissButton = {
                            TextButton(onClick = { updatedTo = null }) { Text("I'll restart later") }
                        },
                    )
                }
                chooser?.let { asked ->
                    IntentChooserSheet(
                        chooser = asked,
                        onPick = { key, always ->
                            chooser = null
                            // The pick is the user's gesture: the handler
                            // that comes back opens without a second ask.
                            lastTouchAt = SystemClock.uptimeMillis()
                            act(NativeActions.answerIntentChooser(asked.token, key, always))
                        },
                        onCancel = {
                            chooser = null
                            act(NativeActions.answerIntentChooser(asked.token, null, false))
                        },
                    )
                }
                pendingOpen?.let { target ->
                    AlertDialog(
                        onDismissRequest = {
                            pendingOpen = null
                            declineIntentTarget(target)
                        },
                        title = { Text("Open ${target.title}?") },
                        text = { Text("This app wants to open ${target.title}.") },
                        confirmButton = {
                            TextButton(onClick = {
                                pendingOpen = null
                                launchIntentTarget(target)
                            }) { Text("Open") }
                        },
                        dismissButton = {
                            TextButton(onClick = {
                                pendingOpen = null
                                declineIntentTarget(target)
                            }) { Text("Cancel") }
                        },
                    )
                }
                pendingPick?.let { pick ->
                    val saving = pick.mode == FilePick.Mode.SAVE
                    AlertDialog(
                        onDismissRequest = {
                            pendingPick = null
                            answerPick(pick, IntArray(0), FilePicks.cancelled())
                        },
                        title = { Text(if (saving) "Save a file?" else "Choose a file?") },
                        text = {
                            Text(
                                if (saving) {
                                    "This app wants you to pick where to save a file. It can only write to the one you pick."
                                } else {
                                    "This app wants you to choose a file for it to open. It only sees the files you choose."
                                },
                            )
                        },
                        confirmButton = {
                            TextButton(onClick = {
                                pendingPick = null
                                launchPick(pick)
                            }) { Text(if (saving) "Choose where" else "Choose") }
                        },
                        dismissButton = {
                            TextButton(onClick = {
                                pendingPick = null
                                answerPick(pick, IntArray(0), FilePicks.cancelled())
                            }) { Text("Cancel") }
                        },
                    )
                }
                if (meshOffAsk) {
                    AlertDialog(
                        onDismissRequest = { meshOffAsk = false },
                        title = { Text("Turn on the mesh?") },
                        text = {
                            Text("This app wants to reach phones around you, but the mesh is off. Turn it on to reach them.")
                        },
                        confirmButton = {
                            TextButton(onClick = {
                                meshOffAsk = false
                                MeshStart.turnOn(this@NappletActivity)
                            }) { Text("Turn on the mesh") }
                        },
                        dismissButton = {
                            TextButton(onClick = { meshOffAsk = false }) { Text("Not now") }
                        },
                    )
                }
                pendingExternal?.let { uri ->
                    AlertDialog(
                        onDismissRequest = { pendingExternal = null },
                        title = { Text("Open this link?") },
                        text = { Text("This app wants to open ${uri.host.orEmpty()} in your browser.") },
                        confirmButton = {
                            TextButton(onClick = {
                                pendingExternal = null
                                ExternalNavigation.openExternally(this@NappletActivity, uri, TAG)
                            }) { Text("Open") }
                        },
                        dismissButton = {
                            TextButton(onClick = { pendingExternal = null }) { Text("Cancel") }
                        },
                    )
                }
            }
        }
    }

    private fun isDark(): Boolean =
        (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES

    /**
     * Dark mode flipped while the napplet is open. The manifest keeps this
     * window alive through a `uiMode` change, so the napplet is not restarted
     * for it: the session hears the new appearance and pushes NAP-THEME's
     * `theme.changed`; the sheet above re-themes on its own. Rotation and
     * resizes land here too; the appearance is unchanged then, and the host
     * sends nothing for an unchanged one.
     */
    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        val id = synchronized(sessionLock) { sessionId }
        if (id.isNotEmpty()) {
            val dark = isDark()
            lifecycleScope.launch(Dispatchers.IO) {
                runCatching { client.nappletSetAppearance(id, dark) }
            }
        }
        if (this::webView.isInitialized) syncChrome()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        installSplashScreen()
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        client = MycoCore.client(this)
        // Until the shell is up there is no napplet to offer back to; it still
        // only sends the window behind, never closes it. Replaced by [onBack]
        // once mounted (a later callback takes precedence).
        onBackPressedDispatcher.addCallback(this) { moveTaskToBack(true) }

        // The extra, else the document URI. A task Android restores from
        // Recents — after Myco's process was restarted, an update installed —
        // is relaunched from a base intent that has lost its extras; with no
        // pointer the window closed at once and the tap landed back in Myco.
        val pointer = intent.getStringExtra(EXTRA_POINTER).orEmpty()
            .ifEmpty { pointerFromDocumentUri(intent.data) }
        if (pointer.isEmpty()) {
            finish()
            return
        }
        // A NAP-INTENT delivery for this window, bound at open. Spent here: a
        // recreate (a grant change, a restart onto an update) must not offer
        // it again.
        val intentToken = intent.getStringExtra(EXTRA_INTENT_TOKEN).orEmpty()
        intent.removeExtra(EXTRA_INTENT_TOKEN)

        // The WebView is built now, while the open below runs, not after it:
        // loading `about:blank` binds the renderer process, and starting that
        // (a fork plus Chromium's load, ~100 ms on a mid-range tablet) used to
        // wait for the resolve to finish first. Nothing of the napplet's is
        // in it yet — the shell origin is only loaded in [mountShell].
        createWebView()

        // Resolve and verify before anything is shown. A napplet that fails any
        // check gets no session and no window — there is no partial render to
        // fall back to, by design. Off the main thread: the resolve reads the
        // relay and the blob store, and with a custom relay configured that is
        // a network round trip. The splash screen covers the wait.
        //
        // The open is not cancellable, and it settles its own session. Back
        // during the splash used to cancel this coroutine mid-call: `onDestroy`
        // ran with `sessionId` still empty and skipped `nappletClose`, and when
        // the JNI call returned the assignment below never ran — the session
        // (the assembled HTML, its outbox channel) sat in `NappletHost.sessions`
        // forever. `NonCancellable` lets the call finish; the hand-off under
        // [sessionLock] is what closes the leak. It happens *inside* the IO
        // block on purpose: a result crossing back to the main thread is
        // discarded when the scope was cancelled meanwhile (prompt
        // cancellation), so anything after `withContext` may never run.
        lifecycleScope.launch {
            val opened = withContext(Dispatchers.IO + NonCancellable) {
                val opened = client.nappletOpen(pointer, intentToken)
                if (opened.ok) {
                    val orphaned = synchronized(sessionLock) {
                        if (windowGone) true else { sessionId = opened.sessionId; false }
                    }
                    if (orphaned) {
                        Log.i(TAG, "napplet $pointer opened after its window closed; session closed")
                        client.nappletClose(opened.sessionId)
                    } else {
                        // Before the shell mounts, so the napplet's first
                        // `theme.get` already answers in the app's mode.
                        runCatching { client.nappletSetAppearance(opened.sessionId, isDark()) }
                    }
                }
                opened
            }
            if (!opened.ok) {
                Log.w(TAG, "napplet $pointer did not open: ${opened.error}")
                // Said out loud: a window that closes on its own reads as a tap
                // that did not register, and hides that the app is gone.
                Toast.makeText(
                    this@NappletActivity,
                    "Couldn't open this app: ${opened.error.orEmpty().ifEmpty { "it isn't on this phone" }}",
                    Toast.LENGTH_LONG,
                ).show()
                finish()
                return@launch
            }
            shellHost = opened.shellHost
            openedPointer = pointer
            bindTokens(opened.sessionId, tokensBeforeOpen.toList())
            tokensBeforeOpen.clear()
            updateReview = opened.updateReview
            appTitle = intent.getStringExtra(EXTRA_TITLE).orEmpty()
                .ifEmpty { opened.title.orEmpty() }
                .ifEmpty { "This app" }
            mountShell()
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun createWebView() {
        webView = WebView(this).apply {
            setBackgroundColor(Color.BLACK)
            settings.javaScriptEnabled = true
            // The shell keeps no state of its own, and the napplet must not have
            // any: its storage is a capability, mediated in Rust, not something
            // the browser hands it. The opaque origin already denies it, and
            // this denies the shell too.
            settings.domStorageEnabled = false
            settings.allowFileAccess = false
            settings.allowContentAccess = false
            settings.mediaPlaybackRequiresUserGesture = false
            webChromeClient = object : WebChromeClient() {
                override fun onShowFileChooser(
                    view: WebView,
                    callback: ValueCallback<Array<Uri>>,
                    params: FileChooserParams,
                ): Boolean {
                    // One picker at a time: a page asking again cancels the first.
                    pendingFiles?.onReceiveValue(null)
                    pendingFiles = callback
                    return try {
                        pickFiles.launch(fileChooserIntent(params.acceptTypes, params.mode == FileChooserParams.MODE_OPEN_MULTIPLE))
                        true
                    } catch (e: ActivityNotFoundException) {
                        Log.w(TAG, "no app can pick files", e)
                        pendingFiles = null
                        callback.onReceiveValue(null)
                        true
                    }
                }
            }
            webViewClient = NappletWebViewClient(
                client = client,
                shellHostOf = { shellHost },
                sessionId = { synchronized(sessionLock) { sessionId } },
                onContentVisible = { syncChrome(); syncGamepadFocus() },
                onRendererGone = { finish() },
                onUnhandledEscape = ::backEscapeUnhandled,
            )
            // A renderer stuck in a script never answers the Escape a back
            // sent, and would otherwise leave back doing nothing at all.
            setWebViewRenderProcessClient(
                object : WebViewRenderProcessClient() {
                    override fun onRenderProcessUnresponsive(
                        view: WebView,
                        renderer: WebViewRenderProcess?,
                    ) {
                        if (backs.outstanding(SystemClock.uptimeMillis())) {
                            Log.w(TAG, "napplet unresponsive after back; closing the window")
                            finish()
                        }
                    }

                    override fun onRenderProcessResponsive(
                        view: WebView,
                        renderer: WebViewRenderProcess?,
                    ) = Unit
                },
            )
            loadUrl("about:blank")
        }
    }

    private fun mountShell() {
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            // WebView 88+ carries this. Older ones need the WebMessagePort
            // fallback, which is not built yet — refuse rather than run a
            // napplet with no way to reach its capabilities.
            Log.w(TAG, "WebView is too old for the capability channel")
            client.nappletClose(sessionId)
            finish()
            return
        }

        // The capability channel. `allowedOriginRules` is this one origin,
        // exactly — a wildcard here would inject the object into every frame the
        // rule matched, which is the failure `addJavascriptInterface` has by
        // construction and this API exists to avoid.
        WebViewCompat.addWebMessageListener(
            webView,
            client.nappletRuntimeObject(),
            setOf("http://$shellHost"),
        ) { _, message, _, isMainFrame, replyProxy ->
            // Only the shell's own frame speaks on this channel. The napplet's
            // iframe cannot reach it, but a nested frame in the shell would be a
            // bug worth refusing rather than trusting.
            if (!isMainFrame) return@addWebMessageListener
            replyChannel = replyProxy
            val frame = message.data ?: return@addWebMessageListener
            // A WebRTC send is answered here, on the main thread: Rust hands it
            // to the connection without waiting, or says it can't and the frame
            // takes the queue. Only while no NAP-WEBRTC frame waits in the queue
            // or on its lane, so nothing of a session is overtaken.
            val webrtc = WebrtcFrame.classify(frame)
            if (webrtcOrder.mayAnswerNow(webrtc)) {
                val replies = runCatching { client.nappletFrameNow(sessionId, frame) }.getOrNull()
                if (replies != null) {
                    for (reply in replies) replyProxy.postMessage(reply)
                    return@addWebMessageListener
                }
            }
            if (!webrtcOrder.enqueue(webrtc)) {
                Log.w(TAG, "napplet WebRTC queue full; frame dropped")
                return@addWebMessageListener
            }
            // Never on this thread: a capability call can wait on the network
            // for seconds, and this is the main thread. Queued in arrival
            // order; the consumer decides what may overlap. A full queue drops
            // the frame rather than the memory: see [inbound].
            val queued = inbound.trySend(Inbound(frame, webrtc))
            if (queued.isFailure) {
                webrtcOrder.done(webrtc)
                if (!queued.isClosed) Log.w(TAG, "napplet frame queue full; frame dropped")
            }
        }

        // The inbound frames, driven off the main thread. Until the handshake
        // has answered, frames run one at a time in order — `shell.ready` must
        // land before the first capability call, or that call is refused as
        // "not established". After it, each frame gets its own coroutine (but
        // for the gamepad and NAP-WEBRTC lanes below, which keep order), so
        // a relay query waiting on a slow relay does not hold up the publish
        // behind it. Rust holds the session only for calls that change it.
        frameJob = lifecycleScope.launch(Dispatchers.IO) {
            // Controller subscription control keeps its arrival order on a lane
            // of its own. Not inline: Rust takes the session to answer it, so a
            // gamepad frame waiting behind a slow `relay.subscribe` would hold
            // up every frame after it. Bounded: a flood only stalls this queue.
            val gamepadFrames = kotlinx.coroutines.channels.Channel<String>(GAMEPAD_QUEUE)
            launch { for (frame in gamepadFrames) relay(frame) }
            // NAP-WEBRTC `send`/`sendBytes`/`close`/`admit` keep the napplet's
            // order on a lane of their own, one at a time: overlapping, two
            // sends could reach Rust swapped, or a send land after its
            // session's close. Not behind [inFlight]: a lane waiting on slow
            // relay calls would stall a game. Never suspends on send:
            // [webrtcOrder] admits at most [WEBRTC_QUEUE] frames. `open` is not
            // on it — see [WebrtcFrame].
            val webrtcFrames = kotlinx.coroutines.channels.Channel<Inbound>(WEBRTC_QUEUE)
            launch {
                for (item in webrtcFrames) {
                    try {
                        relay(item.frame)
                        val closed = WebrtcFrame.closedSession(item.frame)
                        if (closed != null && webrtcSessions.closed(closed)) {
                            withContext(Dispatchers.Main) { syncLowLatency() }
                        }
                    } finally {
                        webrtcOrder.done(item.webrtc)
                    }
                }
            }
            var established = false
            for (item in inbound) {
                val frame = item.frame
                if (!established) {
                    // Strictly one at a time, NAP-WEBRTC frames included.
                    try {
                        if (relay(frame, awaitingInit = true)) established = true
                    } finally {
                        webrtcOrder.done(item.webrtc)
                    }
                    continue
                }
                val webrtc = if (item.webrtc == WebrtcFrame.UNSURE) WebrtcFrame.resolve(frame) else item.webrtc
                if (webrtc.onLane) {
                    webrtcFrames.send(item)
                    continue
                }
                // Not for the lane after all (an `open`, or a big frame that
                // only mentions WebRTC): it holds back no send.
                webrtcOrder.done(item.webrtc)
                if (relayedType(frame)?.startsWith("gamepad.") == true) {
                    gamepadFrames.send(frame)
                    continue
                }
                val slots = if (isResourceCall(frame)) resourceInFlight else inFlight
                launch { slots.withPermit { relay(frame) } }
            }
        }

        // Runtime-initiated frames. A long poll on a background thread rather
        // than a callback into Kotlin: the FFI only runs when called, so the
        // waiting happens on this side — the same shape the BLE and TUN bridges
        // use. Bound to the window's lifecycle, so it stops when the napplet
        // closes rather than outliving it.
        drainJob = lifecycleScope.launch {
            while (isActive) {
                var sessionsChanged = false
                val frames = withContext(Dispatchers.IO) {
                    runCatching { client.nappletNextFrames(sessionId, DRAIN_WAIT_MS) }
                        .getOrDefault(emptyList())
                        .map {
                            if (webrtcSessions.observe(it)) sessionsChanged = true
                            it to sortFrame(it, awaitingInit = false)
                        }
                }
                if (sessionsChanged) syncLowLatency()
                // postMessage is main-thread work; the wait and the sorting
                // above were not.
                for ((frame, kind) in frames) {
                    // A grant changed on the app's sheet: this window's napplet
                    // made its startup calls under the old grants, so start it
                    // over — new session, fresh handshake. Never in place: the
                    // shell runs one napplet for one lifetime.
                    if (kind == Outbound.Relaunch) {
                        recreate()
                        break
                    }
                    if (kind is Outbound.Host) hostCommand(kind.obj) else replyChannel?.postMessage(frame)
                }
            }
        }

        root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        root.addView(
            webView,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            ),
        )
        // Sized to its content, which is nothing until a sheet or dialog is up
        // — and those draw in windows of their own — so it never takes a
        // touch meant for the napplet.
        root.addView(
            overlay(),
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
            ),
        )
        setContentView(root)
        ChromelessChrome.applyInsets(root) { pageOptedIntoFullHeight }

        val taskLabel = intent.getStringExtra(EXTRA_TITLE).orEmpty().ifEmpty { "napplet" }
        ChromelessChrome.applyTaskDescription(this, taskLabel, null)
        // The manifest's icon on the Recents card, once read off the UI thread.
        val iconPointer = intent.getStringExtra(EXTRA_POINTER).orEmpty()
        Thread {
            val icon = NappletIcons.fetch(client, iconPointer) ?: return@Thread
            runOnUiThread {
                if (!isDestroyed) {
                    runCatching { ChromelessChrome.applyTaskDescription(this, taskLabel, icon) }
                }
            }
        }.start()

        // Back is offered to the napplet first, as Escape. See [onBack]. Added
        // after the splash-time callback in onCreate, so this one wins.
        onBackPressedDispatcher.addCallback(this) { onBack() }

        webView.loadUrl("http://$shellHost/")
    }

    /** Which back Escapes are still unanswered, and how many were consumed. */
    private val backs = BackEscapeTracker()

    /**
     * The back gesture, delivered to the napplet as an Escape key it may
     * consume.
     *
     * A napplet has no history to walk: it runs in an opaque-origin `srcdoc`
     * frame where `history.pushState` throws, and the shell never navigates.
     * So back is sent as what it means on the web — Escape, "dismiss" — as a
     * real key-down and key-up into the WebView. The shell keeps focus in the
     * napplet's frame, so the napplet's document receives it.
     *
     * - The napplet called `preventDefault()` on the key-down: it closed a
     *   page or dialog of its own, and the window stays.
     * - It did not: Chromium hands the unhandled key back to the embedder,
     *   and WebView calls [WebViewClient.onUnhandledKeyEvent] with the **same**
     *   `KeyEvent` object dispatched here (Chromium keeps it as the event's
     *   `os_event`, and `WebContentsDelegateAndroid::HandleKeyboardEvent`
     *   passes it back through `AwWebContentsDelegateAdapter`). That lands in
     *   [backEscapeUnhandled], which [leave]s: the window goes to the
     *   background, still running, as Android does for an app at its root.
     *   Back never closes a napplet.
     *
     * A handled key-down is never reported; the key-up's report (or its
     * absence) marks the back consumed. So that no napplet can trap the user
     * by consuming every Escape, only [BackEscapeTracker.MAX_CONSUMED] backs in
     * a row are offered to it without a touch in between; the next leaves the
     * window directly. Every back sends its own Escape, so a rapid second back
     * is simply the napplet's next chance to go back.
     */
    private fun onBack() {
        if (isFinishing) return
        // The review sheet, the link dialog and the restart offer are windows
        // of their own and take back before it reaches this callback; should
        // one ever not, the napplet underneath must not hear an Escape meant
        // for them.
        if (sheetUp()) return
        val view = webView
        // Detached by a renderer crash: nobody is there to answer.
        if (view.parent == null) {
            finish()
            return
        }
        if (!view.hasFocus()) view.requestFocus()
        if (!view.hasFocus()) {
            leave()
            return
        }
        val now = SystemClock.uptimeMillis()
        if (backs.shouldLeaveDirectly(now, lastTouchAt)) {
            Log.i(TAG, "napplet consumed ${BackEscapeTracker.MAX_CONSUMED} backs without a touch; leaving")
            leave()
            return
        }
        backs.sent(now)
        view.dispatchKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ESCAPE, 0))
        view.dispatchKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ESCAPE, 0))
    }

    /**
     * The page left an Escape unhandled. Returns true when it was one [onBack]
     * sent — then it is consumed here, and an unhandled key-down [leave]s the
     * window. Any other Escape (a hardware keyboard) takes the default path.
     */
    private fun backEscapeUnhandled(event: KeyEvent): Boolean {
        val isDown = when (event.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return false
        }
        return when (backs.unhandled(event.downTime, isDown, lastTouchAt)) {
            BackEscapeTracker.Report.NOT_OURS -> false
            BackEscapeTracker.Report.LEAVE -> { leave(); true }
            BackEscapeTracker.Report.CONSUMED -> true
        }
    }

    /**
     * Where back takes you when the napplet doesn't go back itself: out of the
     * window, not out of the napplet. The task moves behind — to Myco's Apps
     * screen or the launcher, wherever you came from — and keeps running with
     * its state, in Recents. Only a broken window (a dead or hung renderer) is
     * ever closed.
     */
    private fun leave() {
        backs.reset()
        moveTaskToBack(true)
    }

    private fun syncChrome() {
        // A remote has no tap to put focus in the page: without this the
        // first D-pad presses only walk Android's focus into the WebView.
        if (onTv && !webView.hasFocus()) webView.requestFocus()
        ChromelessChrome.syncBarContrast(this, webView)
        ChromelessChrome.probeFullHeight(webView) { wants ->
            if (wants != pageOptedIntoFullHeight) {
                pageOptedIntoFullHeight = wants
                ChromelessChrome.requestInsets(root)
            }
        }
    }

    override fun onDestroy() {
        onScreen = false
        lowLatency.release()
        drainJob?.cancel()
        reviewWatch?.cancel()
        frameJob?.cancel()
        inbound.close()
        replyChannel = null
        // Drop the session with the window. Rust ignores every later frame for
        // it, so a leaked WebView cannot keep a capability session alive. An
        // open still in flight sees [windowGone] and closes its own session.
        val toClose = synchronized(sessionLock) {
            windowGone = true
            sessionId
        }
        if (toClose.isNotEmpty()) client.nappletClose(toClose)
        // Fine on a view a renderer crash already detached: `destroy` wants the
        // view out of the hierarchy, not in it.
        if (this::webView.isInitialized) webView.destroy()
        super.onDestroy()
    }

    companion object {
        private const val TAG = "NappletActivity"

        /**
         * How long one drain call waits before coming back empty.
         *
         * Long enough that an idle napplet is not spinning across the FFI,
         * short enough that closing the window is not held up by a call already
         * in flight.
         */
        private const val DRAIN_WAIT_MS = 20_000L

        /** See [inFlight]. */
        private const val MAX_IN_FLIGHT = 8

        /** See [resourceInFlight]. */
        private const val MAX_RESOURCES_IN_FLIGHT = 6

        /** See [inbound]. */
        private const val INBOUND_CAPACITY = 64

        /** Gamepad subscribe/unsubscribe frames waiting their turn, in order. */
        private const val GAMEPAD_QUEUE = 16

        /** NAP-WEBRTC frames queued or running on their lane, at most. See [webrtcOrder]. */
        private const val WEBRTC_QUEUE = 64

        /** One inbound shell frame, and what it is to NAP-WEBRTC (read on arrival). */
        private class Inbound(val frame: String, val webrtc: WebrtcFrame)

        /** A touch this recent stands in for a gesture behind a web link. See [openLink]. */
        private const val GESTURE_WINDOW_MS = 5_000L

        /** How often the review slot is re-read while the sheet is up. */
        private const val REVIEW_POLL_MS = 400L

        /** How long a requested review may take to appear in state before giving up. */
        private const val REVIEW_APPEAR_MS = 3_000L

        /** What a runtime frame asks of this window. See [sortFrame]. */
        private sealed interface Outbound {
            /** For the napplet: posted as it is. */
            data object Post : Outbound
            /** The napplet's `shell.init`: posted, and the handshake is done. */
            data object Init : Outbound
            /** Start the window over. */
            data object Relaunch : Outbound
            /** For this window itself: a link to open, a review to show. */
            class Host(val obj: JSONObject) : Outbound
        }

        /**
         * The runtime's frames lead with `"channel"` (serde writes the tag
         * first), so a frame for the page is known by its first bytes and
         * never parsed whole:
         * - a napplet frame may carry a picture as megabytes of base64, or a
         *   long-form article; it is parsed only while the window still waits
         *   for `shell.init` ([awaitingInit]), and only when small. After the
         *   handshake nothing needs its type, and parsing every delivered
         *   event a second time here was most of a backlog's cost;
         * - the shell's `load` carries the whole napplet (hundreds of KB) and
         *   is for the page alone.
         * The window's own frames are small and parsed. Call off the main
         * thread.
         */
        private fun sortFrame(frame: String, awaitingInit: Boolean): Outbound {
            if (frame.startsWith(NAPPLET_FRAME_PREFIX)) {
                val init = awaitingInit && frame.length <= SMALL_FRAME && relayedType(frame) == "shell.init"
                return if (init) Outbound.Init else Outbound.Post
            }
            if (frame.startsWith(SHELL_FRAME_PREFIX)) return Outbound.Post
            val obj = runCatching { JSONObject(frame) }.getOrNull() ?: return Outbound.Post
            return when (obj.optString("channel")) {
                "relaunch" -> Outbound.Relaunch
                "open-external", "review-napplet", "open-napplet", "open-nsite",
                "choose-intent-handler", "pick-file", "mesh-off" -> Outbound.Host(obj)
                "napplet" -> if (awaitingInit && relayedType(frame) == "shell.init") Outbound.Init else Outbound.Post
                else -> Outbound.Post
            }
        }

        private const val NAPPLET_FRAME_PREFIX = "{\"channel\":\"napplet\""
        private const val SHELL_FRAME_PREFIX = "{\"channel\":\"shell\""

        /** Larger than any `shell.init`; see [sortFrame]. */
        private const val SMALL_FRAME = 64 * 1024

        /**
         * The `type` of a napplet-bound message inside a runtime frame, or null.
         * Parsed rather than searched for: the message body carries text the
         * napplet — or a stranger whose event it subscribed to — chose.
         */
        private fun relayedType(frame: String): String? =
            runCatching {
                val obj = JSONObject(frame)
                if (obj.optString("channel") != "napplet") return null
                obj.optJSONObject("message")?.optString("type")
            }.getOrNull()?.ifEmpty { null }

        /** Whether an inbound frame is a napplet's `resource.*` call. */
        private fun isResourceCall(frame: String): Boolean =
            runCatching {
                val obj = JSONObject(frame)
                obj.optString("channel") == "napplet" &&
                    obj.optJSONObject("message")?.optString("type")?.startsWith("resource.") == true
            }.getOrDefault(false)

        /** `naddr1…`, or the `<npub>:<dtag>` shorthand. */
        const val EXTRA_POINTER = "app.myco.extra.NAPPLET_POINTER"
        const val EXTRA_TITLE = "app.myco.extra.NAPPLET_TITLE"

        /**
         * A NAP-INTENT delivery token: names a payload another napplet sent
         * this one. Grants nothing — Rust binds it only to a window of the
         * napplet it was resolved to, and only once.
         */
        const val EXTRA_INTENT_TOKEN = "app.myco.extra.NAPPLET_INTENT_TOKEN"

        /**
         * A per-napplet document URI, so re-opening one re-surfaces its task.
         *
         * Keyed on the addressable pointer rather than the napplet's identity: a
         * napplet's identity is its aggregate hash and changes on every build, so
         * keying the *task* on it would strand the old Recents card on every
         * update. The session still pins the hash — see the design doc §7.8.
         */
        fun documentUri(pointer: String): Uri = Uri.parse("$DOCUMENT_PREFIX$pointer")

        /**
         * The pointer a [documentUri] carries, or "" when `uri` is not one.
         * Read from the raw string, the way [documentUri] wrote it (unencoded):
         * a decoded path would turn a `d` tag's `%` escapes into something else,
         * and a `?` or `#` in it would cut it short.
         */
        fun pointerFromDocumentUri(uri: Uri?): String {
            val raw = uri?.toString() ?: return ""
            return if (raw.startsWith(DOCUMENT_PREFIX)) raw.removePrefix(DOCUMENT_PREFIX) else ""
        }

        private const val DOCUMENT_PREFIX = "myco://napplet/"

        /**
         * The intent that opens a napplet as its own fullscreen task — from the
         * Apps grid, a home-screen shortcut, or an added review's Open — so all
         * of them land in the same task rather than a second card for one app.
         */
        fun intent(context: Context, pointer: String, title: String, intentToken: String = ""): Intent =
            Intent(context, NappletActivity::class.java).apply {
                action = Intent.ACTION_VIEW
                // Keyed on the addressable pointer, not the napplet's identity:
                // its identity is its aggregate hash and changes every build, so
                // keying the task on it would strand the Recents card on update.
                data = documentUri(pointer)
                putExtra(EXTRA_POINTER, pointer)
                putExtra(EXTRA_TITLE, title)
                if (intentToken.isNotEmpty()) putExtra(EXTRA_INTENT_TOKEN, intentToken)
                addFlags(Intent.FLAG_ACTIVITY_NEW_DOCUMENT)
            }
    }
}

/**
 * Serves the shell page, and nothing else.
 *
 * The napplet's own bytes never pass through here — they are pushed over the
 * capability channel and assigned to `srcdoc`. Serving them at this origin would
 * make them reachable by URL, and anything navigating to that URL would run the
 * napplet as the shell origin.
 *
 * Shell bytes land in the **main frame only**, and that is enforced here in
 * [shouldInterceptRequest], not only in [shouldOverrideUrlLoading]: Chromium
 * does not offer subframe http(s) navigations to the latter, so a napplet
 * setting `location.href` to the shell URL arrives here as a subframe request
 * and is refused. Inert while the sandbox keeps the frame's origin opaque, but
 * the invariant is checked rather than assumed.
 *
 * @param onRendererGone the renderer process died; the window closes itself.
 * @param onUnhandledEscape an Escape the page left unhandled; true when the
 *   window took it (see `NappletActivity.onBack`).
 */
private class NappletWebViewClient(
    private val client: AppCoreClient,
    /** Empty until the open lands; until then the view holds only `about:blank`. */
    private val shellHostOf: () -> String,
    private val sessionId: () -> String,
    private val onContentVisible: () -> Unit,
    private val onRendererGone: () -> Unit,
    private val onUnhandledEscape: (KeyEvent) -> Boolean,
) : WebViewClient() {

    /**
     * Only an Escape is looked at: the back gesture arrives as one, and when
     * the page does not consume it, this is where it comes back. Everything
     * else keeps WebView's default, which hands it to the view hierarchy.
     */
    override fun onUnhandledKeyEvent(view: WebView, event: KeyEvent) {
        if (event.keyCode == KeyEvent.KEYCODE_ESCAPE && onUnhandledEscape(event)) return
        super.onUnhandledKeyEvent(view, event)
    }

    private val shellHost: String get() = shellHostOf()

    // Only the shell's page: the `about:blank` the view was warmed with
    // commits before the window has any chrome to sync.
    override fun onPageCommitVisible(view: WebView, url: String) {
        if (isShell(url)) onContentVisible()
    }

    override fun onPageFinished(view: WebView, url: String) {
        if (isShell(url)) onContentVisible()
    }

    private fun isShell(url: String): Boolean {
        val host = shellHost
        return host.isNotEmpty() && Uri.parse(url).host?.equals(host, ignoreCase = true) == true
    }

    /**
     * The renderer died — a napplet that allocated until OOM, or any crash in
     * the page. Returning `true` is what keeps WebView from killing the app
     * process (its default on API 26+): the mesh node, the relay, the blob
     * store and every other window stay up, and only this window closes.
     * The dead view leaves the hierarchy first so nothing paints or scripts
     * against it; the Activity's `onDestroy` still calls `destroy()` on it.
     */
    override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
        Log.w(
            "NappletActivity",
            "napplet renderer gone: crashed=${detail.didCrash()} " +
                "priority=${detail.rendererPriorityAtExit()}; closing the window",
        )
        (view.parent as? ViewGroup)?.removeView(view)
        onRendererGone()
        return true
    }

    /**
     * The shell never navigates, and the napplet's frame never leaves.
     *
     * This is the boundary that keeps the shell origin the shell's: a navigation
     * away and back, or into an nsite host, would put other content inside the
     * origin the capability channel is scoped to.
     *
     * The napplet's iframe is `sandbox="allow-scripts"`, which still lets it
     * navigate *itself* — `location.href = …` — and this callback fires for
     * that too. Refused outright: a subframe navigation is either the napplet
     * trying to reach the network around its CSP, or trying to fire a system
     * intent (`intent:`, `tel:`, a browser) with no one having tapped anything.
     * A link the shell itself would open externally needs a gesture behind it.
     */
    override fun shouldOverrideUrlLoading(
        view: WebView,
        request: WebResourceRequest,
    ): Boolean {
        val uri = request.url
        // The shell's own initial load is not a navigation request.
        if (request.isForMainFrame &&
            uri.host?.equals(shellHost, ignoreCase = true) == true &&
            uri.path == "/"
        ) {
            return false
        }
        if (!request.isForMainFrame) {
            Log.w("NappletActivity", "napplet frame tried to navigate to $uri; refused")
            return true
        }
        if (ExternalNavigation.staysInPage(uri)) return true
        if (!request.hasGesture()) {
            Log.w("NappletActivity", "shell navigation to $uri without a gesture; refused")
            return true
        }
        return ExternalNavigation.openExternally(view.context, uri, "NappletActivity")
    }

    override fun shouldInterceptRequest(
        view: WebView,
        request: WebResourceRequest,
    ): WebResourceResponse? {
        val uri = request.url
        val host = uri.host.orEmpty()
        val shellHost = shellHost

        // This window's shell origin, and only it. Everything else is answered
        // with a refusal rather than handed to the network: the shell loads
        // nothing external, and the napplet's CSP already forbids it — this is
        // the belt to that braces, so a request that slips past the CSP (a
        // frame navigation, a WebView quirk) still reaches nothing. Another
        // napplet's shell origin is refused here just as firmly as an nsite
        // host: each window serves itself.
        // Before the open lands there is no shell origin, and nothing is
        // served — a host-less URL must not match the empty one.
        if (shellHost.isEmpty() || !host.equals(shellHost, ignoreCase = true)) {
            return WebResourceResponse(
                "text/plain",
                "utf-8",
                403,
                "Forbidden",
                emptyMap(),
                ByteArrayInputStream(ByteArray(0)),
            )
        }

        // A delivered blob's bytes, fetched by the shell — how NAP-RESOURCE
        // bytes reach the page without riding the JSON channel. A subresource
        // request, so the main-frame rule below cannot apply; the path's
        // token, which only the shell holds, is the gate, and Rust checks it
        // with the grant and the delivery. This runs on WebView's IO thread.
        val blobPath = uri.path.orEmpty()
        if (blobPath.startsWith(BLOB_PREFIX)) {
            val parts = blobPath.removePrefix(BLOB_PREFIX).split('/')
            val bytes = if (parts.size == 2) {
                runCatching { client.nappletBlob(sessionId(), parts[0], parts[1]) }.getOrNull()
            } else {
                null
            }
            return if (bytes != null) {
                WebResourceResponse(
                    "application/octet-stream",
                    null,
                    200,
                    "OK",
                    mapOf("Cache-Control" to "no-store"),
                    ByteArrayInputStream(bytes),
                )
            } else {
                WebResourceResponse(
                    "text/plain",
                    "utf-8",
                    404,
                    "Not Found",
                    mapOf("Cache-Control" to "no-store"),
                    ByteArrayInputStream(ByteArray(0)),
                )
            }
        }

        // The shell page is a main-frame document, never a subframe's. The
        // napplet's iframe navigating itself here would otherwise be handed
        // the trusted shell page, and `shouldOverrideUrlLoading` never sees
        // that navigation (see the class doc).
        if (!request.isForMainFrame) {
            Log.w("NappletActivity", "subframe request for shell path ${uri.path}; refused")
            return WebResourceResponse(
                "text/plain",
                "utf-8",
                403,
                "Forbidden",
                emptyMap(),
                ByteArrayInputStream(ByteArray(0)),
            )
        }

        val path = uri.path?.ifEmpty { "/" } ?: "/"
        if (path != "/" && path != "/index.html") {
            return WebResourceResponse(
                "text/plain",
                "utf-8",
                404,
                "Not Found",
                emptyMap(),
                ByteArrayInputStream(ByteArray(0)),
            )
        }

        return WebResourceResponse(
            "text/html",
            "utf-8",
            200,
            "OK",
            // No caching: the shell is compiled into the binary and changes with
            // the app, and a stale one would be a stale capability channel.
            mapOf("Cache-Control" to "no-store"),
            ByteArrayInputStream(client.nappletShellPage().toByteArray()),
        )
    }

    private companion object {
        /** `/_blob/<token>/<sha256>`; see [shouldInterceptRequest]. */
        const val BLOB_PREFIX = "/_blob/"
    }
}

/**
 * The picker intent for an `<input type="file" accept="…">`.
 *
 * Not [WebChromeClient.FileChooserParams.createIntent]: it takes only the
 * first accept entry and passes it on as a MIME type, so `accept=".csv,text/csv"`
 * asked the picker for files of type ".csv" — none — and nothing could be
 * chosen. Here every entry counts: extensions become MIME types, CSV gets the
 * names Android also files it under, and anything unrecognised opens the
 * picker to all files rather than to none.
 */
internal fun fileChooserIntent(accept: Array<String>?, multiple: Boolean): Intent {
    val mimes = acceptedMimeTypes(accept)
    return Intent(Intent.ACTION_GET_CONTENT).apply {
        addCategory(Intent.CATEGORY_OPENABLE)
        type = mimes.singleOrNull() ?: "*/*"
        if (mimes.size > 1) putExtra(Intent.EXTRA_MIME_TYPES, mimes.toTypedArray())
        if (multiple) putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
    }
}

/** MIME types for an `accept` list; empty means "any file". */
internal fun acceptedMimeTypes(accept: Array<String>?): List<String> {
    val out = linkedSetOf<String>()
    for (raw in accept.orEmpty().flatMap { it.split(',') }) {
        val a = raw.trim().lowercase()
        when {
            a.isEmpty() -> Unit
            a.startsWith(".") -> {
                val ext = a.removePrefix(".")
                EXTRA_MIMES[ext]?.let(out::addAll)
                    ?: android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)?.let(out::add)
                    // An extension nobody knows: let the user find it among all files.
                    ?: return emptyList()
            }
            a.contains('/') -> {
                out.add(a)
                MIME_ALIASES[a]?.let(out::addAll)
            }
            else -> return emptyList()
        }
    }
    return out.toList()
}

/** Extensions whose files Android labels in more than one way. */
private val EXTRA_MIMES = mapOf(
    "csv" to listOf("text/csv", "text/comma-separated-values", "application/csv", "text/plain"),
    "json" to listOf("application/json", "text/plain"),
    "glb" to listOf("model/gltf-binary", "application/octet-stream"),
)

private val MIME_ALIASES = mapOf(
    "text/csv" to listOf("text/comma-separated-values", "application/csv"),
)

/**
 * One `WIFI_MODE_FULL_LOW_LATENCY` lock (API 29+, Myco's floor). Android
 * honours it only while the app is in the foreground with the screen on, so
 * it costs nothing once the window is gone; [release] still gives it back on
 * pause so a backgrounded game does not hold it.
 */
private class LowLatencyWifi(context: android.content.Context) {
    private val lock: android.net.wifi.WifiManager.WifiLock? = runCatching {
        val wifi = context.getSystemService(android.net.wifi.WifiManager::class.java)
        wifi?.createWifiLock(android.net.wifi.WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "myco:webrtc")
            ?.apply { setReferenceCounted(false) }
    }.getOrNull()

    @Synchronized
    fun want() {
        val l = lock ?: return
        if (!l.isHeld) {
            runCatching { l.acquire() }
            Log.i("MycoWebrtc", "low-latency Wi-Fi on")
        }
    }

    @Synchronized
    fun release() {
        val l = lock ?: return
        if (l.isHeld) {
            runCatching { l.release() }
            Log.i("MycoWebrtc", "low-latency Wi-Fi off")
        }
    }
}


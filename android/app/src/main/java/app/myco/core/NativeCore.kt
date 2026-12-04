package app.myco.core

import android.content.Context

/**
 * JNI bindings to `libmyco_core.so`. The contract is a Redux-style reducer:
 * `dispatchJson(actionJson) -> stateJson`, with a monotonic `rev` in the state.
 * See docs/reference/ffi-surface.md.
 */
internal object NativeCore {
    init {
        System.loadLibrary("myco_core")
    }

    external fun initializeAndroidContext(context: Context)
    external fun fetchSoftwareRelease(handle: Long, online: Boolean): String

    /** Hold the newest signed release APK to share through neighborhoods; JSON of the release,
     *  or throws [java.io.IOException] with why it isn't held. Blocking. */
    @Throws(java.io.IOException::class)
    external fun prepareSoftwareRelease(handle: Long, internet: Boolean, installedApk: String, abi: String): String

    /** SHA-256 (lowercase hex) of Myco's release signing certificate — the one pin. */
    external fun releaseCertSha256(): String

    /** Write the kept release APK to [dest], re-checked against [sha256]. Blocking. */
    @Throws(java.io.IOException::class)
    external fun exportSoftwareRelease(handle: Long, sha256: String, dest: String)
    external fun appNew(dataDir: String, appVersion: String): Long
    external fun appFree(handle: Long)
    external fun stateJson(handle: Long): String
    external fun refreshJson(handle: Long): String
    external fun dispatchJson(handle: Long, actionJson: String): String

    /**
     * Serve one nsite request for the in-app WebView's `shouldInterceptRequest`
     * (the TUN-independent serve path). Returns a framed byte array:
     * `[u32 BE header-len][header JSON][body]`, where the header JSON is
     * `{status, contentType, headers}`. `range` is the request's `Range` header
     * (empty string if none). Blocks while the in-process gateway serves direct
     * from the local relay + Blossom.
     */
    // --- account ---------------------------------------------------------
    // Outside the reducer: the secret must not ride in every state snapshot,
    // and the avatar is bytes.

    /** The logged-in `nsec1…`; empty while logged out. Show only after the warning. */
    external fun accountRevealNsec(handle: Long): String

    /** The nearby secret to advertise (8 hex); empty while Nearby is off. */
    external fun nearbySecret(handle: Long): String

    /** The account's avatar bytes; empty while there is none. */
    external fun accountAvatar(handle: Long): ByteArray

    /** An installed napplet's verified icon bytes, or null for generic artwork. */
    external fun nappletIcon(handle: Long, pointer: String): ByteArray?

    /** A verified napplet icon by hash (an install sheet's preview), or null. */
    external fun iconBlob(handle: Long, sha256: String, mime: String): ByteArray?

    // --- external signer (NIP-55) -----------------------------------------

    /** The next signer request as JSON, or "" when [timeoutMs] passed. **Blocks.** */
    external fun signerNextRequest(handle: Long, timeoutMs: Long): String

    /** Answer a signer request: [result] when [error] is empty. */
    external fun signerRespond(handle: Long, id: String, result: String, error: String)

    // --- napplets --------------------------------------------------------
    // The shell page and the injected object name come from Rust rather than
    // being written twice, so the page and the code that registers its channel
    // cannot drift apart.

    external fun nappletShellPage(): String
    external fun nappletRuntimeObject(): String

    /**
     * Resolve + verify a napplet and open a session. Returns a JSON result.
     *
     * Takes no grant list on purpose: grants are read from the Library on the
     * Rust side, so an intent that starts [app.myco.NappletActivity] cannot hand
     * a napplet capabilities the user never approved.
     */
    external fun nappletOpen(handle: Long, pointer: String, token: String): String

    /**
     * Bind a NAP-INTENT delivery token to a window already open (the handler
     * window brought forward rather than created). True when bound.
     */
    external fun nappletBindIntent(handle: Long, sessionId: String, token: String): Boolean

    /**
     * Open a `napplet.link` from outside the app. Returns one command as JSON
     * (`open-napplet`, `open-nsite`, `choose-intent-handler`) or
     * `link-refused`. [pick] is the handler key the user chose on a chooser
     * this call put up before, or `""`.
     */
    external fun nappletLink(handle: Long, url: String, pick: String): String

    // --- Nearby's file share (`neighbor/files.rs`) -----------------------

    /** Seal a file for Nearby: [fd] detached for Rust, [metaJson] `{name, mime}`. Answers `{ok, link?, name?, size?, error?}`. */
    external fun nearbyShare(handle: Long, fd: Int, metaJson: String): String

    /** A shared file's link this phone can open, as JSON, or "" when [text] isn't one. */
    external fun nearbyLink(text: String): String

    /** Whether Nearby can serve the file [link] names: "yes", "no" or "unknown". Asks over links: off the main thread. */
    external fun nearbyHas(handle: Long, link: String): String

    /** Fetch, open and write the file [link] names into [fd]. Answers `{ok, error?}`. */
    external fun nearbySave(handle: Long, link: String, fd: Int): String

    /** Carry one shell frame; returns the frames to send back, one JSON object each. */
    external fun nappletFrame(handle: Long, sessionId: String, frameJson: String): Array<String>?

    /** A frame answered without waiting, or null to queue it for [nappletFrame]. */
    external fun nappletFrameNow(handle: Long, sessionId: String, frameJson: String): Array<String>?

    /**
     * Wait for frames the runtime wants to send unprompted (subscription
     * deliveries), up to `timeoutMs`. Returns a JSON array, empty on timeout.
     *
     * **Blocks** — call it from a background thread, never the UI thread.
     */
    external fun nappletNextFrames(handle: Long, sessionId: String, timeoutMs: Long): Array<String>?

    /**
     * The bytes of a blob this window's napplet was delivered, or null — for
     * the shell's `/_blob/<token>/<sha256>` fetch. Background thread only.
     */
    external fun nappletBlob(handle: Long, sessionId: String, token: String, sha256: String): ByteArray?

    /**
     * Tell a window's session whether the app is drawing dark, so NAP-THEME
     * answers with the matching theme and pushes `theme.changed` when it
     * changes. Brief: takes the session lock only.
     */
    external fun nappletSetAppearance(handle: Long, sessionId: String, dark: Boolean)

    /**
     * The aggregate of the version now served for this window's napplet when it
     * is newer than the one the window opened, else "". Reads the relay —
     * background thread only.
     */
    external fun nappletNewerVersion(handle: Long, sessionId: String): String

    /** Drop a window's session. */
    external fun nappletClose(handle: Long, sessionId: String)

    /**
     * The answer to a NAP-FS pick: [fds] detached descriptors for what the
     * user chose, described by [metaJson] in the same order. Rust owns the
     * descriptors from this call on, whatever happens to the answer.
     */
    external fun nappletFsPicked(handle: Long, sessionId: String, token: String, fds: IntArray, metaJson: String)

    external fun gatewayGet(
        handle: Long,
        host: String,
        path: String,
        range: String,
        allowSync: Boolean,
    ): ByteArray

    // --- BLE byte-bridge (see docs/reference/ffi-surface.md "BLE bridge") ---
    // The Kotlin radio (BleRadio) calls these to push inbound bytes/events and
    // pull outbound bytes. The Rust core calls back into the BleRadio object for
    // control (listen/connect/advertise/scan/close).

    /** Create the bridge over a BleRadio, inject it into the core, return a handle. */
    external fun bleBridgeNew(appHandle: Long, radio: Any): Long

    /** Retract a shut-down radio from the core's slot, without freeing the
     *  handle. The core then parks until a live radio is injected, rather than
     *  driving one whose sockets are already closed. */
    external fun bleBridgeClear(bridgeHandle: Long)
    external fun bleBridgeFree(bridgeHandle: Long)

    /** Kotlin → Rust pushes (non-blocking). */
    external fun bleDeliverInbound(bridgeHandle: Long, addr: String, sendMtu: Int, recvMtu: Int): Long
    external fun bleDeliverConnectResult(
        bridgeHandle: Long, connectId: Long, ok: Boolean, addr: String, sendMtu: Int, recvMtu: Int,
    ): Long
    external fun bleDeliverScan(bridgeHandle: Long, addr: String, psm: Int, rssi: Int)

    /** A peer's self-advertised display name, read from its BLE scan response.
     *  Takes no bridge handle: the name never enters the fips bridge, it lands
     *  in Myco's own address-keyed record. Unauthenticated by nature. */
    external fun bleDeliverAdvertName(addr: String, name: String)
    external fun bleChannelDeliverRecv(bridgeHandle: Long, chId: Long, data: ByteArray, len: Int): Boolean
    external fun bleChannelClosed(bridgeHandle: Long, chId: Long)

    /** Whether the scan loop is live right now, pushed from the scan
     *  callback's own start/stop/retry-failure sites. Observed radio state for
     *  the developer diagnostics UI only. */
    external fun bleDeliverScanningState(bridgeHandle: Long, on: Boolean)

    /** Whether the advertiser is live right now, pushed from the advertise
     *  callback's own install/clear sites. Observed radio state for the
     *  developer diagnostics UI only. */
    external fun bleDeliverAdvertisingState(bridgeHandle: Long, on: Boolean)

    /** Rust → Kotlin pull (blocks up to timeoutMs): >0 len, 0 timeout, -1 closed. */
    external fun bleChannelNextSend(bridgeHandle: Long, chId: Long, out: ByteArray, timeoutMs: Int): Int

    // --- Wi-Fi Aware control bridge (see docs/design/fips/wifi-aware-interop.md) ---
    // Control-plane only: no byte bridge. The AwareRadio drives discovery
    // itself and pushes peer reachability into the core's platform peer queue;
    // the bytes ride the ordinary UDP transport over the Aware data-path
    // interface.

    /** Aware data path up: peer `npub` reachable at `addr` ("[fe80::x%ifindex]:port"),
     *  observed on `lane` ("aware" for the Wi-Fi Aware radio, "udp" for the
     *  LAN/AP radio). Both lanes ride the same fips UDP transport and are
     *  otherwise indistinguishable, so `lane` is the disambiguation the Dev
     *  tab renders — it is recorded core-side and never reaches fips. */
    external fun awarePeerFound(npub: String, addr: String, lane: String)

    /** Aware data path to `npub` lost: close the pooled UDP session. `lane`
     *  must match the lane that pushed the corresponding [awarePeerFound],
     *  so a stale loss from one lane cannot clobber a fresher record from
     *  the other. */
    external fun awarePeerLost(npub: String, lane: String)

    /** Whether the Aware publish/subscribe session pair is live right now —
     *  the Aware analogue of a BLE scan. Observed radio state for the
     *  developer diagnostics UI only. */
    external fun awareSetDiscovering(on: Boolean)

    /** The underlying network's real DNS servers, comma-separated. The mesh
     *  tunnel advertises only its own sentinel resolver, so these are where the
     *  core relays every non-`.fips` query — without them the device resolves
     *  nothing but mesh names. */
    external fun setUpstreamDns(servers: String)

    /** Turn the full-tunnel SOCKS exit on (`"host:port"` of a SOCKS5 proxy on a
     *  mesh exit node) or off (`""`). While on, every non-mesh TCP packet the
     *  tunnel captures is carried through that proxy, and DNS with it. */
    external fun setSocksExit(proxy: String)

    /** Raw fd of the UDP transport socket carrying `lane` (`"aware"` or
     *  `"udp"`), if the core has announced one newer than `sinceVersion`.
     *  Blocks up to `timeoutMs`.
     *
     *  The node binds **one socket per lane** and the core labels each fd with
     *  the lane it belongs to, so a radio can only ever receive its own — never
     *  the other lane's, which it would then pin to the wrong [android.net.Network]
     *  and black-hole. Bind what comes back with `Network.bindSocket`: a
     *  local-only network (a Wi-Fi Aware NDP, the `!FIPS` AP) otherwise loses
     *  handshake replies to a competing validated default network (e.g.
     *  cellular), and a socket marked with one network cannot reach the other
     *  lane's peers at all.
     *
     *  Returns `(version shl 32) or fd` — JNI has no tuple, and two calls could
     *  not be made atomic. An unchanged version means nothing newer arrived;
     *  a new version with `fd` -1 means the node stopped and withdrew the
     *  socket, so forget the old number. Pass the returned version back next
     *  time. Poll in a slow loop: the latest socket per lane is retained, so a
     *  radio started after the node still learns it, and a node restart bumps
     *  the version even if the kernel reuses the fd number. */
    external fun nextUdpTransportFd(lane: String, sinceVersion: Long, timeoutMs: Int): Long

    // --- USB accessory bridge ---
    /** Hand an opened Android Open Accessory to the node's USB transport. `fd`
     *  is a descriptor from `ParcelFileDescriptor.detachFd()`: ownership passes
     *  to the core, which closes it when the link ends — never close it here.
     *  Accessories opened before the node runs are held until it does. */
    external fun usbAttachAccessory(fd: Int): Boolean

    /** Hand a USB device this phone is host of to the node: `fd` is a detached
     *  duplicate of `UsbDeviceConnection.getFileDescriptor()`, owned by the core
     *  from here. The node switches it into accessory mode — it then comes back
     *  as a new device, handed over again — or links with it if it already is
     *  an accessory. */
    external fun usbAttachHostDevice(fd: Int): Boolean

    // --- TUN packet bridge (the app-owned TUN; the VpnService pumps these) ---
    /** Hand the native pump a TUN descriptor (`ParcelFileDescriptor.dup().detachFd()`):
     *  ownership passes to the core, which moves every packet between it and the
     *  mesh itself. Replaces any pump already running. */
    external fun tunStartPump(fd: Int): Boolean

    /** Move the running pump onto a re-established tunnel's descriptor (same
     *  ownership rule as [tunStartPump]), keeping the core's queue and the
     *  firewall's flows. True once the old descriptor is no longer used, so the
     *  old tunnel may be closed; false means the pump is stopped and must be
     *  started afresh with [tunStartPump]. Blocks for at most two seconds. */
    external fun tunSwapPump(fd: Int): Boolean

    /** Stop the native TUN pump; it closes its descriptor within a quarter second. */
    external fun tunStopPump()

    /** "Let other FIPS apps use this node" (`fipsnode.NodeSharing`). Off lets
     *  every attached app go. */
    external fun nodeShareSetEnabled(enabled: Boolean)

    /** Attach the app with [uid]: `{"fd": n, "grant": {…}}`, the fd ours to
     *  adopt and hand over, or `{"error": "…"}`. */
    external fun nodeShareAttach(uid: Int): String

    /** One `fips_host::share::Request` from the app with [uid], as JSON; the
     *  `Response` as JSON. Blocks: call it on a Binder thread. */
    external fun nodeShareRequest(uid: Int, requestJson: String): String

    /** Let the app with [uid] go and free its ports. */
    external fun nodeShareDetach(uid: Int)
}

package app.myco.vpn

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.ProxyInfo
import android.net.VpnService
import android.os.ParcelFileDescriptor
import android.util.Log
import app.myco.MainActivity
import app.myco.R
import app.myco.core.NativeCore
import java.net.Inet6Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * The **app-owned TUN**: a [VpnService] that owns the TUN fd and hands a duplicate
 * of it to the core's native pump ([NativeCore.tunStartPump]), which moves IPv6
 * packets between it and the FIPS node. It routes **only `fd00::/8`** (the mesh
 * ULA), plus two IPv6 probe /128s on networks without IPv6 internet, so normal
 * internet traffic is untouched — this is not a full-tunnel VPN. Inbound, the
 * core's firewall (`fips_host::tun`) lets through replies to connections apps
 * made, not new connections to them.
 *
 * The node installs the bridge channels when it starts (BLE on); this service just
 * moves bytes. With it up, a native socket to a peer's link service
 * (`[fd00::peer]:4873`, the only port Myco serves to other phones) routes over
 * the mesh, so neighborhoods can share apps and updates.
 *
 * It also advertises the in-mesh sentinel resolver `fd00::53` as the VPN's DNS
 * server and leaves every app on the tunnel (no [Builder.addAllowedApplication]
 * restriction), so **any app** — not just Myco — can resolve `<npub>.fips` names
 * and reach mesh addresses directly. The native TUN pump answers those DNS
 * queries through the node's resolver (see `fips_host::tun`); everything
 * else stays off this route, so normal internet is untouched.
 *
 * ### Exit mode
 * Given an [EXTRA_EXIT_PROXY] address, the service also advertises an HTTP proxy
 * to every app on the tunnel, so their web traffic egresses through a proxy
 * running on a mesh **exit node** — letting a phone with no internet of its own
 * browse the public web over the mesh. Android's [ProxyInfo] is unreliable with
 * an IPv6 literal, so the proxy is advertised as `127.0.0.1:<port>` and a small
 * loopback relay ([ExitRelay]) carries those connections to the exit's mesh
 * address. Because the exit is named by npub, `<npub>.fips:8080` works and the
 * exit need not peer this device directly — FIPS forwards multi-hop.
 *
 * A `socks5://host:port` exit is a **full tunnel** instead: the service claims
 * the default routes (all public IPv4, and `::/0`), and the native core carries
 * every non-mesh TCP connection — from any app, proxy-aware or not — to that
 * SOCKS5 proxy, DNS included (see `myco-core`'s `socks_exit`). Private and
 * multicast IPv4 stay off the tunnel, so the LAN keeps working.
 */
class MycoVpnService : VpnService() {
    private var tun: ParcelFileDescriptor? = null
    private val running = AtomicBoolean(false)
    @Volatile private var relay: ExitRelay? = null

    // Live config; a start intent carrying a different one re-establishes.
    @Volatile private var curUla: String = ""
    @Volatile private var curMtu: Int = 0
    @Volatile private var curExit: String = ""
    /** Whether the live tunnel carries the IPv6 probe routes (see the route
     *  block in startTun). */
    @Volatile private var curProbeRoutes: Boolean = false

    /** Watches for IPv6 internet appearing/vanishing underneath, which changes
     *  whether the tunnel needs the probe routes. Registered while the TUN is up. */
    private var netCallback: ConnectivityManager.NetworkCallback? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopTun()
            stopSelf()
            return START_NOT_STICKY
        }
        startTun(
            intent?.getStringExtra(EXTRA_ULA).orEmpty(),
            intent?.getIntExtra(EXTRA_MTU, 0) ?: 0,
            intent?.getStringExtra(EXTRA_EXIT_PROXY).orEmpty(),
        )
        return START_STICKY
    }

    private fun startTun(ula: String, mtuHint: Int, exitProxy: String) {
        if (ula.isEmpty()) {
            stopSelf()
            return
        }
        // See the route block below; computed up front so a change in the
        // underlying network's IPv6 also counts as a config change.
        // A SOCKS exit only counts once it parses: a malformed one must not
        // claim the default routes with nothing behind them.
        val socks = isSocksExit(exitProxy) && parseExit(exitProxy, 1080) != null
        val probeRoutes = wantProbeRoutes(socks)

        // Already up on this exact config — nothing to do. A changed one (the
        // user set or cleared the exit, or IPv6 appeared/vanished underneath)
        // re-establishes: Android fixes a tunnel's routes at establish(), so a
        // new tunnel is built *first* and the native pump moved onto it, then
        // the old one closed (see handOver). The node, the core's queue and
        // the firewall's flows carry on; apps see no gap.
        val reconfig = running.get()
        if (reconfig) {
            if (ula == curUla && mtuHint == curMtu && exitProxy == curExit &&
                probeRoutes == curProbeRoutes
            ) {
                return
            }
            Log.i(TAG, "reconfiguring TUN (exit='$exitProxy', probeRoutes=$probeRoutes)")
        }
        startForegroundCompat()

        // The TUN MTU must be >= the IPv6 minimum (1280); FIPS's effective MTU
        // (transport_mtu - 77) is usually below that, so the real fit is the MSS
        // clamp (effective - 60) applied in the native bridge. Use the FIPS hint
        // only when it's already >= 1280 (a larger-MTU transport).
        val mtu = if (mtuHint in 1280..1500) mtuHint else 1280

        // In exit mode, stand the loopback relay up first — we need its port to
        // advertise the proxy below. A reconfig with the same exit keeps the
        // running relay; a new one replaces it once the new tunnel is up.
        val exit = parseExit(exitProxy, if (socks) 1080 else 8080)
        val oldRelay = relay
        val newRelay: ExitRelay? = when {
            reconfig && exitProxy == curExit -> oldRelay
            exit != null && !socks -> try {
                ExitRelay(exit.first, exit.second).also { it.start() }
            } catch (t: Throwable) {
                Log.e(TAG, "exit relay failed to start", t)
                null
            }
            else -> null
        }
        val relayPort: Int = newRelay?.localPort ?: -1

        // The fd stays non-blocking (establish()'s default): the native pump waits
        // on it with poll(). See fips_host::tun's pump for why neither a spin
        // nor a blocking read will do.
        val builder = Builder()
            .setSession("Myco mesh")
            .setMtu(mtu)
            .addAddress(ula, 128) // this node's IPv6 ULA
            // A dummy IPv4 address (no IPv4 route) keeps the IPv4 family
            // "configured" so Myco's own IPv4 (the online fallback) bypasses the
            // VPN instead of being blacked out by an IPv6-only tunnel.
            .addAddress("10.255.255.254", 32)
            .addRoute("fd00::", 8) // the mesh ULA range — the only traffic we carry
            .setConfigureIntent(configIntent())

        // On a network with no IPv6 internet, two host routes keep `.fips`
        // names resolving. `.fips` names are AAAA-only, and two probes decide
        // whether an AAAA query is made at all: netd's (a UDP connect() to
        // `2000::`, emulating AI_ADDRCONFIG) and Chromium's own, so WebView and
        // most browsers (a UDP connect() to Google's DNS
        // `2001:4860:4860::8888`, cached 60 s). A tunnel offering only
        // `fd00::/8` fails both: no AAAA query, no `.fips` name — or, with
        // netd's alone, one that dies a minute into a browser session. A /128
        // to each probe address passes them while claiming no real destination
        // — connect() sends nothing — so apps' real IPv6 connects still fail
        // fast and fall back to IPv4. (From fips2go's FipsVpnService.)
        //
        // On a network with IPv6 internet the probes pass on their own, and the
        // routes stay off: they would capture real traffic to those addresses,
        // which the tunnel drops. Outside a SOCKS exit, never `::/0`: it would
        // capture every app's IPv6, Myco's own included, and drop it. When this
        // decision flips, the tunnel is re-established and the pump moved onto
        // it (handOver).
        if (probeRoutes) IPV6_PROBE_ROUTES.forEach { builder.addRoute(it, 128) }
        // SOCKS exit: a full tunnel. Claim the default routes, all public IPv4
        // and `::/0`, so every app's traffic reaches the pump. Myco's own mesh
        // lanes are pinned to their networks with bindSocket and stay off the
        // tunnel; its own internet traffic rides the exit like everyone else's,
        // and the exit's upstream socket needs the tunnel's `fd00::/8`.
        if (socks) {
            builder.addRoute("::", 0)
            PUBLIC_IPV4.forEach { cidr ->
                val (a, len) = cidr.split("/")
                builder.addRoute(a, len.toInt())
            }
        }
        // Advertise the in-mesh sentinel resolver so every app on the VPN can
        // resolve `<npub>.fips` names system-wide. The native TUN pump answers
        // queries to this address (see fips_host::tun); it never leaves the
        // device. Never the tunnel's own address: the kernel would deliver
        // queries to it locally, where nothing answers. No addAllowedApplication
        // restriction — leaving every app on the VPN is what lets e.g. a
        // browser reach a resolved fd00:: address, not just Myco's own sync
        // engine. Outside a SOCKS exit only fd00::/8 (and the probe /128s) is
        // captured, so normal internet is unaffected for all apps.
        try {
            builder.addDnsServer(DNS_SENTINEL)
        } catch (e: Exception) {
            Log.w(TAG, "addDnsServer($DNS_SENTINEL) failed", e)
        }
        if (relayPort > 0) {
            // Point every app's web traffic at the loopback relay, which carries
            // it to the exit's proxy over the mesh. Proxied requests go to
            // 127.0.0.1 — loopback, reachable regardless of routes — so this
            // needs no default route of its own, and Myco's own transports (the
            // AP UDP lane, mDNS, BLE) stay on the real network.
            // `.fips` names are mesh-local and already reachable directly (the
            // sentinel resolver answers them and fd00::/8 is routed), so they
            // must NOT go to the exit — it has no reason to resolve a mesh name
            // and the request would die there. Excluding them keeps mesh
            // browsing working while exit mode is on.
            builder.setHttpProxy(
                ProxyInfo.buildDirectProxy("127.0.0.1", relayPort, listOf("*.fips")),
            )
            Log.i(TAG, "exit mode: proxy 127.0.0.1:$relayPort -> mesh $exitProxy (except *.fips)")
        }
        val pfd = try {
            builder.establish()
        } catch (t: Throwable) {
            Log.e(TAG, "establish failed", t)
            null
        }
        if (pfd == null) {
            Log.e(TAG, "establish() returned null — VPN not consented or Builder rejected (ula=$ula)")
            establishFailedAt = android.os.SystemClock.elapsedRealtime()
            if (newRelay !== oldRelay) newRelay?.close()
            if (reconfig) {
                // The live tunnel is untouched; keep it rather than lose the mesh.
                Log.e(TAG, "keeping the current tunnel")
                return
            }
            relay?.close()
            relay = null
            android.widget.Toast.makeText(
                this,
                "Couldn't start the mesh adapter — another VPN may be active. " +
                    "Turn off any always-on VPN, then try again.",
                android.widget.Toast.LENGTH_LONG,
            ).show()
            stopSelf()
            return
        }
        // The sentinel is the *only* resolver we advertise. Listing the real
        // ones alongside it does not work: the OS is free to send a `.fips`
        // query to any server in the list, and a real resolver denies it
        // authoritatively — so mesh names resolve or not depending on which
        // server was picked. Instead the core relays every non-`.fips` query to
        // these itself (see fips_host::tun), keeping one answer for one question.
        NativeCore.setUpstreamDns(
            underlyingDnsServers(socks, probeRoutes).joinToString(",") { it.hostAddress ?: "" },
        )
        NativeCore.setSocksExit(
            if (socks && exit != null) {
                val (h, p) = exit
                if (':' in h) "[$h]:$p" else "$h:$p"
            } else {
                ""
            },
        )
        val previous = tun
        tun = pfd
        if (newRelay !== oldRelay) oldRelay?.close()
        relay = newRelay
        curUla = ula
        curMtu = mtuHint
        curExit = exitProxy
        curProbeRoutes = probeRoutes
        running.set(true)
        tunnelUp.value = true
        watchUnderlyingNetworks()
        // The core pumps a duplicate; `tun` stays ours, and closing it is what
        // takes the interface down.
        val pumping = if (previous != null) handOver(pfd, previous) else startPump(pfd)
        if (!pumping) Log.e(TAG, "native TUN pump not running; mesh traffic will not flow")
        Log.i(
            TAG,
            "mesh TUN up at $ula (route fd00::/8, dns $DNS_SENTINEL" +
                "${if (probeRoutes) ", IPv6 probe routes" else ""}" +
                "${if (relayPort > 0) ", exit on" else ""}" +
                "${if (socks) ", socks exit on" else ""})",
        )
    }

    /** Start the native pump on a duplicate of [pfd]. */
    private fun startPump(pfd: ParcelFileDescriptor): Boolean =
        runCatching { NativeCore.tunStartPump(pfd.dup().detachFd()) }
            .onFailure { Log.e(TAG, "could not start the native TUN pump", it) }
            .getOrDefault(false)

    /**
     * Move the native pump from [previous] onto [next], a tunnel just
     * established to replace it, then close [previous] — in that order, so the
     * core never reads a closed tunnel and the mesh never goes down. If the
     * core cannot move it (its old threads did not stop in time), fall back to
     * what a reconfig used to do: stop the pump, close the old tunnel, start
     * the pump on the new one.
     */
    private fun handOver(next: ParcelFileDescriptor, previous: ParcelFileDescriptor): Boolean {
        val swapped = runCatching { NativeCore.tunSwapPump(next.dup().detachFd()) }
            .onFailure { Log.w(TAG, "could not move the native TUN pump", it) }
            .getOrDefault(false)
        if (!swapped) {
            Log.w(TAG, "TUN swap failed; restarting the native pump")
            NativeCore.tunStopPump()
        }
        try {
            previous.close()
        } catch (_: Exception) {
        }
        return swapped || startPump(next)
    }

    /**
     * Re-run the probe-route decision when the networks underneath change
     * (Wi-Fi with real IPv6 comes or goes, cellular hands over). [startTun] is
     * idempotent for an unchanged config, so this only re-establishes when the
     * answer flips.
     */
    private fun watchUnderlyingNetworks() {
        if (netCallback != null) return
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            private fun recheck() {
                if (!running.get()) return
                // A callback landing while the tunnel is being torn down must
                // not drive startTun with an empty ULA, which would take the
                // "nothing to serve" branch and stopSelf() the whole tunnel.
                val ula = curUla
                if (ula.isEmpty()) return
                // Only the probe-route decision depends on the networks
                // underneath, so leave the tunnel alone unless it changed.
                val socks = isSocksExit(curExit) && parseExit(curExit, 1080) != null
                if (wantProbeRoutes(socks) == curProbeRoutes) return
                startTun(ula, curMtu, curExit)
            }
            override fun onAvailable(network: android.net.Network) = recheck()
            override fun onLost(network: android.net.Network) = recheck()
            override fun onLinkPropertiesChanged(
                network: android.net.Network,
                lp: android.net.LinkProperties,
            ) = recheck()
        }
        netCallback = cb
        runCatching { cm.registerDefaultNetworkCallback(cb) }
            .onFailure { Log.w(TAG, "registerDefaultNetworkCallback failed", it); netCallback = null }
    }

    private fun unwatchUnderlyingNetworks() {
        val cb = netCallback ?: return
        netCallback = null
        runCatching { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb) }
    }

    /**
     * Whether the tunnel needs the IPv6 probe routes: no IPv6 internet
     * underneath, and no SOCKS exit (whose `::/0` already covers them).
     */
    private fun wantProbeRoutes(socks: Boolean): Boolean = !socks && !underlyingHasIpv6Internet()

    /**
     * The underlying networks' DNS servers, filtered to those our own routes do
     * **not** capture — a resolver we swallow and drop is worse than none, since
     * the OS would wait out a timeout on it.
     *
     * IPv4 is kept: the tunnel carries no IPv4 route outside a SOCKS exit, and
     * under one non-`.fips` DNS goes through the exit, not these. IPv6 is not
     * safe under a SOCKS exit's `::/0`, nor at a probe route's address, and
     * never in `fc00::/7`, which our `fd00::/8` mesh route covers.
     */
    private fun underlyingDnsServers(socks: Boolean, probeRoutes: Boolean): List<InetAddress> {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return emptyList()
        return try {
            // The network traffic actually leaves by first: another one's
            // resolvers (a roaming SIM's, with Wi-Fi up) may not answer from here.
            val active = cm.activeNetwork
            cm.allNetworks.sortedByDescending { it == active }.asSequence()
                .filter { n ->
                    val caps = cm.getNetworkCapabilities(n)
                    caps != null &&
                        !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) &&
                        caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                }
                .flatMap { n -> cm.getLinkProperties(n)?.dnsServers.orEmpty().asSequence() }
                .filter { a ->
                    when {
                        a !is Inet6Address -> true // IPv4: never captured
                        socks -> false // ::/0 would swallow it
                        probeRoutes && IPV6_PROBE_ROUTES.any {
                            InetAddress.getByName(it) == a
                        } -> false
                        a.isLinkLocalAddress -> false
                        else -> (a.address[0].toInt() and 0xfe) != 0xfc // not fc00::/7
                    }
                }
                .distinct()
                .toList()
        } catch (t: Throwable) {
            Log.w(TAG, "could not read underlying DNS servers", t)
            emptyList()
        }
    }

    /**
     * True if some non-VPN network the device is on has **IPv6 internet**: an
     * IPv6 default route and a global address. Addresses alone are not enough —
     * Wi-Fi with SLAAC addresses but no default route (an expired router
     * advertisement) is common, and fails the probes. Link-local (`fe80::/10`)
     * and unique-local (`fc00::/7`, which includes the mesh's own `fd00::/8`)
     * addresses don't count.
     *
     * Fails safe to `false` (add the probe routes) — that keeps `.fips`
     * resolving, and it is only wrong on a network we couldn't read, where it
     * costs at most traffic to two addresses.
     */
    private fun underlyingHasIpv6Internet(): Boolean {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return false
        return try {
            cm.allNetworks.any { network ->
                val caps = cm.getNetworkCapabilities(network) ?: return@any false
                // Skip VPNs (including our own) — we want what's underneath.
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return@any false
                if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) return@any false
                val lp = cm.getLinkProperties(network) ?: return@any false
                val hasDefaultRoute = lp.routes.any { r ->
                    r.destination.prefixLength == 0 && r.destination.address is Inet6Address
                }
                hasDefaultRoute && lp.linkAddresses.any { la ->
                    val a = la.address
                    a is Inet6Address && !a.isLinkLocalAddress && !a.isLoopbackAddress &&
                        !a.isAnyLocalAddress && !a.isMulticastAddress &&
                        (a.address[0].toInt() and 0xfe) != 0xfc // not fc00::/7
                }
            }
        } catch (t: Throwable) {
            Log.w(TAG, "could not inspect underlying networks for IPv6", t)
            false
        }
    }

    /** Tear the tun + relay down without stopping the service. */
    private fun teardown() {
        running.set(false)
        NativeCore.tunStopPump()
        try {
            tun?.close()
        } catch (_: Exception) {
        }
        tun = null
        tunnelUp.value = false
        relay?.close()
        relay = null
        NativeCore.setSocksExit("")
        curUla = ""
        curMtu = 0
        curExit = ""
        curProbeRoutes = false
    }

    private fun stopTun() {
        val wasRunning = running.get()
        // Only here, not in teardown(): a reconfig runs from inside the
        // network callback, which must not unregister itself mid-dispatch.
        unwatchUnderlyingNetworks()
        teardown()
        stopForeground(STOP_FOREGROUND_REMOVE)
        if (wasRunning) Log.i(TAG, "mesh TUN down")
    }

    /** Another VPN app took the slot (or the user revoked ours). The system
     *  is about to close our interface; the default implementation stops the
     *  service, which tears the tunnel down through [onDestroy]. Logged, so a
     *  mesh that goes quiet has its cause in the log; recovery is the
     *  activity's [isUp] check once the slot is ours again. */
    override fun onRevoke() {
        Log.w(TAG, "VPN slot revoked — another VPN app took it, or consent was withdrawn")
        super.onRevoke()
    }

    override fun onDestroy() {
        stopTun()
        super.onDestroy()
    }

    private fun startForegroundCompat() {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr.createNotificationChannel(
            NotificationChannel(CHANNEL, "Myco mesh", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Mesh network adapter"
            },
        )
        val notif: Notification = Notification.Builder(this, CHANNEL)
            .setContentTitle("Myco")
            .setContentText("Mesh adapter active")
            .setSmallIcon(R.mipmap.ic_launcher)
            .setOngoing(true)
            .build()
        startForeground(NOTIF_ID, notif)
    }

    private fun configIntent(): PendingIntent =
        PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE,
        )

    /**
     * A loopback TCP relay: accepts on `127.0.0.1:0` and forwards each connection
     * verbatim to the exit node's HTTP proxy at `[host]:port` over the mesh. A
     * dumb byte pipe — the browser speaks the proxy protocol (CONNECT/GET)
     * end-to-end with the exit's proxy; we only carry the bytes, so the exit does
     * the DNS and the egress and a phone with no internet still works.
     *
     * The upstream socket is deliberately NOT [protect]ed: it must ride this same
     * VPN (route `fd00::/8`) into FIPS and out over the mesh. Replies come back
     * on that socket, never into the listener, so there is no loop.
     */
    private inner class ExitRelay(private val host: String, private val port: Int) {
        private val server = ServerSocket().apply {
            reuseAddress = true
            bind(InetSocketAddress(InetAddress.getByName("127.0.0.1"), 0))
        }
        val localPort: Int get() = server.localPort
        private val alive = AtomicBoolean(true)
        private var acceptThread: Thread? = null

        fun start() {
            acceptThread = Thread({ acceptLoop() }, "myco-exit-accept").apply { start() }
        }

        private fun acceptLoop() {
            while (alive.get()) {
                val client = try {
                    server.accept()
                } catch (_: Exception) {
                    break
                }
                Thread({ handle(client) }, "myco-exit-conn").start()
            }
        }

        private fun handle(client: Socket) {
            val upstream = try {
                // NO_PROXY is essential: a bare Socket() picks up the process's
                // proxy settings, which Android populates from the very proxy
                // this service advertises — so the relay's own upstream socket
                // would be routed back into the relay.
                val target = InetSocketAddress(InetAddress.getByName(host), port)
                Log.d(TAG, "exit upstream -> $target")
                Socket(java.net.Proxy.NO_PROXY).apply { connect(target, 10_000) }
            } catch (t: Throwable) {
                Log.w(TAG, "exit upstream connect [$host]:$port failed", t)
                try { client.close() } catch (_: Exception) {}
                return
            }
            client.tcpNoDelay = true
            upstream.tcpNoDelay = true
            Thread({ pipe(client, upstream) }, "myco-exit-up").start()
            Thread({ pipe(upstream, client) }, "myco-exit-down").start()
        }

        private fun pipe(from: Socket, to: Socket) {
            val buf = ByteArray(8192)
            try {
                val ins = from.getInputStream()
                val outs = to.getOutputStream()
                while (true) {
                    val n = ins.read(buf)
                    if (n < 0) break
                    outs.write(buf, 0, n)
                    outs.flush()
                }
            } catch (_: Exception) {
            } finally {
                try { to.shutdownOutput() } catch (_: Exception) {}
                try { from.shutdownInput() } catch (_: Exception) {}
                if (from.isClosed || to.isClosed) {
                    try { from.close() } catch (_: Exception) {}
                    try { to.close() } catch (_: Exception) {}
                }
            }
        }

        fun close() {
            alive.set(false)
            try { server.close() } catch (_: Exception) {}
            acceptThread?.interrupt()
        }
    }

    companion object {

        const val EXTRA_ULA = "app.myco.extra.ULA"
        const val EXTRA_MTU = "app.myco.extra.MTU"
        const val EXTRA_EXIT_PROXY = "app.myco.extra.EXIT_PROXY"
        // In-mesh sentinel DNS resolver (matches fips_host::tun::DNS_SENTINEL). Inside
        // the routed fd00::/8 range but never a node's own address, so query
        // packets reach the app-owned-TUN pump instead of being delivered locally.
        private const val DNS_SENTINEL = "fd00::53"

        /** The addresses of the two IPv6 reachability probes (netd's, and
         *  Chromium's), routed as /128s on networks with no IPv6 internet. */
        private val IPV6_PROBE_ROUTES = listOf("2000::", "2001:4860:4860::8888")
        private const val ACTION_STOP = "app.myco.vpn.STOP"
        private const val CHANNEL = "myco_mesh"
        private const val NOTIF_ID = 42
        private const val TAG = "MycoVpn"

        /** Whether the tunnel is established right now. Process-wide so the
         *  activity can tell "slot is ours but no tunnel" apart from a healthy
         *  mesh: after [onRevoke] the slot can come back to us silently — on
         *  Android 12+ `VpnService.prepare()` re-authorises a previously
         *  consented app without a dialog — and nothing else restarts us. */
        private val tunnelUp = MutableStateFlow(false)

        /** Observable counterpart of [isUp], with the same single source of truth. */
        val tunnelState = tunnelUp.asStateFlow()

        fun isUp(): Boolean = tunnelUp.value

        /** `elapsedRealtime` of the last `establish()` that failed; 0 if none has. */
        @Volatile
        private var establishFailedAt = 0L

        /**
         * Whether `establish()` has failed at or after [since] (an
         * `elapsedRealtime`). The setup popup reads this right after the VPN
         * consent: consent given and then no tunnel almost always means another
         * app's VPN holds the slot (see `MeshSetup.tunnel`).
         */
        fun establishFailedSince(since: Long): Boolean = establishFailedAt != 0L && establishFailedAt >= since

        /**
         * Parse an exit-proxy spec into (host, port). Accepts `<npub>.fips:8080`,
         * `[fd00::ab]:8080`, `fd00::ab 8080`, `host:8080`, or a bare host
         * (default port [defaultPort]), and tolerates a pasted `http(s)://…/`
         * or `socks5://` URL. Returns null when [spec] is blank or unparseable.
         */
        fun parseExit(spec: String, defaultPort: Int = 8080): Pair<String, Int>? {
            var s = spec.trim()
            s = s.replace(Regex("^(https?|socks5)://", RegexOption.IGNORE_CASE), "")
            // Drop a path but never a port — only cut at '/' (IPv6 literals use
            // brackets, so they carry no slashes).
            val slash = s.indexOf('/')
            if (slash >= 0) s = s.substring(0, slash)
            s = s.trim()
            if (s.isEmpty()) return null
            return try {
                when {
                    s.startsWith("[") -> {
                        val close = s.indexOf(']')
                        val host = s.substring(1, close)
                        val port = s.substring(close + 1).removePrefix(":").ifEmpty { "$defaultPort" }
                        host to port.toInt()
                    }
                    ' ' in s -> {
                        val (h, p) = s.split(Regex("\\s+"), limit = 2)
                        h to p.toInt()
                    }
                    s.count { it == ':' } == 1 -> {
                        val (h, p) = s.split(":", limit = 2)
                        h to p.toInt()
                    }
                    else -> s to defaultPort // bare host, or a bracket-less IPv6 literal
                }
            } catch (_: Exception) {
                null
            }
        }

        /** Whether [spec] names a SOCKS5 exit — a full tunnel, not an HTTP proxy. */
        fun isSocksExit(spec: String): Boolean = spec.trim().startsWith("socks5://", ignoreCase = true)

        /** All IPv4 except this-network, private, loopback, link-local and
         *  multicast/reserved (0/8, 10/8, 127/8, 169.254/16, 172.16/12,
         *  192.168/16, 224/3) — the SOCKS exit's routes. Pre-API-33 VpnService
         *  has no excludeRoute, so the complement is spelled out. */
        private val PUBLIC_IPV4 = listOf(
            "1.0.0.0/8", "2.0.0.0/7", "4.0.0.0/6", "8.0.0.0/7", "11.0.0.0/8", "12.0.0.0/6",
            "16.0.0.0/4", "32.0.0.0/3", "64.0.0.0/3", "96.0.0.0/4", "112.0.0.0/5", "120.0.0.0/6",
            "124.0.0.0/7", "126.0.0.0/8", "128.0.0.0/3", "160.0.0.0/5", "168.0.0.0/8",
            "169.0.0.0/9", "169.128.0.0/10", "169.192.0.0/11", "169.224.0.0/12", "169.240.0.0/13",
            "169.248.0.0/14", "169.252.0.0/15", "169.255.0.0/16", "170.0.0.0/7", "172.0.0.0/12",
            "172.32.0.0/11", "172.64.0.0/10", "172.128.0.0/9", "173.0.0.0/8", "174.0.0.0/7",
            "176.0.0.0/4", "192.0.0.0/9", "192.128.0.0/11", "192.160.0.0/13", "192.169.0.0/16",
            "192.170.0.0/15", "192.172.0.0/14", "192.176.0.0/12", "192.192.0.0/10", "193.0.0.0/8",
            "194.0.0.0/7", "196.0.0.0/6", "200.0.0.0/5", "208.0.0.0/4",
        )

        fun start(context: Context, ula: String, mtu: Int, exitProxy: String = "") {
            context.startService(
                Intent(context, MycoVpnService::class.java)
                    .putExtra(EXTRA_ULA, ula)
                    .putExtra(EXTRA_MTU, mtu)
                    .putExtra(EXTRA_EXIT_PROXY, exitProxy),
            )
        }

        fun stop(context: Context) {
            context.startService(
                Intent(context, MycoVpnService::class.java).setAction(ACTION_STOP),
            )
        }
    }
}

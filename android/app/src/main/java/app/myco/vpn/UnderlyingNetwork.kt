package app.myco.vpn

import java.net.Inet6Address
import java.net.InetAddress

/**
 * What [MycoVpnService] needs to know about one network the device is on,
 * read from its `NetworkCapabilities` and `LinkProperties`. Plain data so the
 * choices below can be unit-tested off the device.
 */
internal data class NetSnapshot(
    /** The `Network`, kept only to recognise the system's default. */
    val id: Any,
    val vpn: Boolean,
    val internet: Boolean,
    val validated: Boolean,
    /** False for a network kept up in the background (cellular with Wi-Fi up). */
    val foreground: Boolean,
    /** Lower is preferred: ethernet, Wi-Fi, cellular, anything else. */
    val transportRank: Int,
    /** An IPv6 default route and a global IPv6 address (see [hasIpv6Internet]). */
    val ipv6Internet: Boolean,
    val dns: List<InetAddress>,
)

/** The decisions the VPN service takes from the networks underneath it. */
internal object UnderlyingNetwork {

    /**
     * The network the device's traffic actually leaves by.
     *
     * Myco is itself on its VPN, so `ConnectivityManager.activeNetwork` and the
     * default-network callback name the VPN, not what is underneath; the
     * caller passes the system's pick separately ([systemDefault], from a
     * best-matching callback on Android 12+, or `activeNetwork` when that is
     * not a VPN). It counts once validated. Without one: the best validated,
     * foreground network — background cellular with Wi-Fi up is not where
     * traffic goes. Only with nothing validated, any network claiming
     * internet, so a captive or still-validating network is judged rather
     * than none.
     */
    fun pick(nets: List<NetSnapshot>, systemDefault: Any?): NetSnapshot? {
        val candidates = nets.filter { !it.vpn && it.internet }
        candidates.firstOrNull { it.id == systemDefault && it.validated }?.let { return it }
        val order = compareBy<NetSnapshot>({ !it.foreground }, { it.transportRank })
        return candidates.filter { it.validated }.minWithOrNull(order)
            ?: candidates.firstOrNull { it.id == systemDefault }
            ?: candidates.minWithOrNull(order)
    }

    /**
     * Whether the tunnel needs the IPv6 probe routes: the network traffic
     * leaves by has no IPv6 internet, and there is no SOCKS exit (whose
     * `::/0` already covers them). No network at all counts as no IPv6 —
     * adding the routes keeps `.fips` resolving and costs at most traffic to
     * two addresses.
     */
    fun wantProbeRoutes(socks: Boolean, picked: NetSnapshot?): Boolean =
        !socks && picked?.ipv6Internet != true

    /**
     * The resolvers the core relays non-`.fips` queries to: [picked]'s, so
     * they answer from where the query leaves. Only if it has none we can use,
     * the other networks' — better a far resolver than none.
     */
    fun upstreamDns(
        nets: List<NetSnapshot>,
        picked: NetSnapshot?,
        socks: Boolean,
        probeRoutes: Boolean,
        probeAddresses: List<InetAddress>,
    ): List<InetAddress> {
        fun usable(n: NetSnapshot) =
            n.dns.filter { usableDns(it, socks, probeRoutes, probeAddresses) }
        val own = picked?.let(::usable).orEmpty()
        if (own.isNotEmpty()) return own.distinct()
        return nets.filter { !it.vpn && it.internet && it !== picked }
            .flatMap(::usable)
            .distinct()
    }

    /**
     * Whether [a] is a resolver our own routes do **not** capture — one we
     * swallow and drop is worse than none, since the OS would wait out a
     * timeout on it. IPv4 is kept: the tunnel carries no IPv4 route outside a
     * SOCKS exit, and under one non-`.fips` DNS goes through the exit, not
     * these. IPv6 is not safe under a SOCKS exit's `::/0`, nor at a probe
     * route's address, and never in `fc00::/7`, which our `fd00::/8` mesh
     * route covers.
     */
    fun usableDns(
        a: InetAddress,
        socks: Boolean,
        probeRoutes: Boolean,
        probeAddresses: List<InetAddress>,
    ): Boolean = when {
        a !is Inet6Address -> true
        socks -> false
        probeRoutes && a in probeAddresses -> false
        a.isLinkLocalAddress -> false
        else -> !isUniqueLocal(a)
    }

    /**
     * IPv6 internet: an IPv6 default route and a global address. Addresses
     * alone are not enough — Wi-Fi with SLAAC addresses but no default route
     * (an expired router advertisement) is common, and fails the probes.
     * Link-local (`fe80::/10`) and unique-local (`fc00::/7`, which includes
     * the mesh's own `fd00::/8`) addresses don't count.
     */
    fun hasIpv6Internet(hasIpv6DefaultRoute: Boolean, addresses: List<InetAddress>): Boolean =
        hasIpv6DefaultRoute && addresses.any { a ->
            a is Inet6Address && !a.isLinkLocalAddress && !a.isLoopbackAddress &&
                !a.isAnyLocalAddress && !a.isMulticastAddress && !isUniqueLocal(a)
        }

    private fun isUniqueLocal(a: Inet6Address) = (a.address[0].toInt() and 0xfe) == 0xfc
}

/**
 * Trailing-edge debounce with a ceiling: a burst of network callbacks is
 * evaluated once, [quietMs] after the last of it, but never later than
 * [maxWaitMs] after the first — so a network that keeps reporting changes
 * (cellular signal strength) cannot starve the evaluation. The final state is
 * never dropped: every [delayFor] reschedules the one pending run, which reads
 * the state when it fires. Not thread-safe; confined to one handler thread.
 */
internal class Debounce(private val quietMs: Long, private val maxWaitMs: Long) {
    private var firstAt = -1L

    /** A change arrived at [now]; how long to (re)schedule the run for. */
    fun delayFor(now: Long): Long {
        if (firstAt < 0) firstAt = now
        return minOf(quietMs, maxOf(0L, firstAt + maxWaitMs - now))
    }

    /** The scheduled run is happening; the next change starts a new burst. */
    fun fired() {
        firstAt = -1L
    }
}

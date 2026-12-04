package app.myco.vpn

import java.net.InetAddress
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class UnderlyingNetworkTest {

    private fun ip(s: String): InetAddress = InetAddress.getByName(s)

    private fun net(
        id: String,
        vpn: Boolean = false,
        internet: Boolean = true,
        validated: Boolean = true,
        foreground: Boolean = true,
        rank: Int = 1,
        ipv6: Boolean = false,
        dns: List<String> = emptyList(),
    ) = NetSnapshot(id, vpn, internet, validated, foreground, rank, ipv6, dns.map(::ip))

    private val probes = listOf(ip("2000::"), ip("2001:4860:4860::8888"))

    private val wifiV4 = net("wifi", rank = 1, ipv6 = false, dns = listOf("192.168.1.1"))
    private val cellV6 = net("cell", rank = 2, ipv6 = true, dns = listOf("10.0.0.53", "2a00::53"))
    private val ourVpn = net("vpn", vpn = true, ipv6 = true, dns = listOf("fd00::53"))

    @Test
    fun theSystemDefaultWinsOnceValidated() {
        val nets = listOf(ourVpn, wifiV4, cellV6)
        assertEquals("cell", UnderlyingNetwork.pick(nets, "cell")?.id)
        assertEquals("wifi", UnderlyingNetwork.pick(nets, "wifi")?.id)
    }

    @Test
    fun ipv4OnlyWifiWithBackgroundCellularStillWantsProbeRoutes() {
        // Cellular kept up in the background has IPv6, but traffic leaves by
        // Wi-Fi: judging "any network" would drop the routes and `.fips`.
        val bgCell = cellV6.copy(foreground = false)
        val picked = UnderlyingNetwork.pick(listOf(ourVpn, wifiV4, bgCell), null)
        assertEquals("wifi", picked?.id)
        assertTrue(UnderlyingNetwork.wantProbeRoutes(socks = false, picked = picked))
    }

    @Test
    fun aDyingUnvalidatedWifiLosesToValidatedCellular() {
        val dying = wifiV4.copy(validated = false, ipv6Internet = true)
        val picked = UnderlyingNetwork.pick(listOf(dying, cellV6), "wifi")
        assertEquals("cell", picked?.id)
    }

    @Test
    fun withNothingValidatedAnyInternetNetworkIsJudged() {
        val captive = wifiV4.copy(validated = false)
        assertEquals("wifi", UnderlyingNetwork.pick(listOf(ourVpn, captive), null)?.id)
        assertNull(UnderlyingNetwork.pick(listOf(ourVpn), null))
        assertTrue(UnderlyingNetwork.wantProbeRoutes(socks = false, picked = null))
    }

    @Test
    fun validatedForegroundPrefersWifiOverCellularWithoutASystemPick() {
        assertEquals("wifi", UnderlyingNetwork.pick(listOf(cellV6, wifiV4), null)?.id)
    }

    @Test
    fun aSocksExitNeverWantsProbeRoutes() {
        assertFalse(UnderlyingNetwork.wantProbeRoutes(socks = true, picked = wifiV4))
        assertFalse(UnderlyingNetwork.wantProbeRoutes(socks = false, picked = cellV6))
    }

    @Test
    fun upstreamDnsFollowsThePickedNetwork() {
        // Home Wi-Fi to LTE: the router's address must not linger.
        val nets = listOf(ourVpn, wifiV4, cellV6)
        val onWifi = UnderlyingNetwork.upstreamDns(nets, wifiV4, false, true, probes)
        assertEquals(listOf(ip("192.168.1.1")), onWifi)
        val onCell = UnderlyingNetwork.upstreamDns(nets, cellV6, false, false, probes)
        assertEquals(listOf(ip("10.0.0.53"), ip("2a00::53")), onCell)
    }

    @Test
    fun upstreamDnsFallsBackToOtherNetworksOnlyWhenThePickedHasNone() {
        val bare = net("wifi", dns = listOf("fe80::1"))
        val got = UnderlyingNetwork.upstreamDns(listOf(ourVpn, bare, cellV6), bare, false, false, probes)
        assertEquals(listOf(ip("10.0.0.53"), ip("2a00::53")), got)
        // Never our own tunnel's sentinel.
        assertEquals(emptyList<InetAddress>(), UnderlyingNetwork.upstreamDns(listOf(ourVpn), null, false, false, probes))
    }

    @Test
    fun resolversOurRoutesCaptureAreDropped() {
        assertTrue(UnderlyingNetwork.usableDns(ip("8.8.8.8"), true, true, probes))
        assertFalse(UnderlyingNetwork.usableDns(ip("2a00::53"), true, false, probes))
        assertFalse(UnderlyingNetwork.usableDns(ip("2001:4860:4860::8888"), false, true, probes))
        assertTrue(UnderlyingNetwork.usableDns(ip("2001:4860:4860::8888"), false, false, probes))
        assertFalse(UnderlyingNetwork.usableDns(ip("fd12::1"), false, false, probes))
        assertFalse(UnderlyingNetwork.usableDns(ip("fe80::1"), false, false, probes))
    }

    @Test
    fun ipv6InternetNeedsADefaultRouteAndAGlobalAddress() {
        val global = listOf(ip("fe80::1"), ip("2a01::5"))
        assertTrue(UnderlyingNetwork.hasIpv6Internet(true, global))
        assertFalse(UnderlyingNetwork.hasIpv6Internet(false, global))
        assertFalse(UnderlyingNetwork.hasIpv6Internet(true, listOf(ip("fe80::1"), ip("fd00::5"), ip("10.0.0.2"))))
    }
}

class DebounceTest {

    @Test
    fun aBurstIsJudgedOnceAfterItGoesQuiet() {
        val d = Debounce(quietMs = 1_500, maxWaitMs = 5_000)
        assertEquals(1_500, d.delayFor(0))
        assertEquals(1_500, d.delayFor(1_000)) // rescheduled: fires at 2_500
        d.fired()
        assertEquals(1_500, d.delayFor(10_000)) // a new burst starts afresh
    }

    @Test
    fun aChattyNetworkCannotPostponeItPastTheCeiling() {
        val d = Debounce(quietMs = 1_500, maxWaitMs = 5_000)
        d.delayFor(0)
        assertEquals(1_500, d.delayFor(3_000))
        assertEquals(1_000, d.delayFor(4_000)) // due at 5_000, not 5_500
        assertEquals(0, d.delayFor(6_000)) // overdue: run now
    }
}

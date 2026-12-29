package io.github.madeye.meow.bg

import java.net.Inet6Address
import java.net.InetAddress
import org.junit.Assert.*
import org.junit.Test

class WifiIdentityTest {
    @Test fun physical_dns_vectors() {
        fun mapped(host: String) = Inet6Address.getByAddress(null,
            ByteArray(10) + byteArrayOf(-1, -1) + InetAddress.getByName(host).address, 0)
        val link = InetAddress.getByName("fe80::53")
        val input = listOf(mapped(VpnService.PRIVATE_VLAN4_ROUTER), mapped("192.0.2.1"),
            InetAddress.getByName("192.0.2.1"), link, Inet6Address.getByAddress(null, link.address, 7))
        val host = link.hostAddress
        assertEquals(listOf("192.0.2.1", "$host%7"), filterSystemDnsAddresses(input))
        assertEquals(listOf("192.0.2.1", "$host%5", "$host%7"), filterSystemDnsAddresses(input) { 5 })
        assertEquals(listOf("192.0.2.1", "$host%7"), filterSystemDnsAddresses(input) { 7 })
    }

    @Test fun onlyPhysicalCallbacksSupportIdentity() {
        for (api in 24..27) {
            assertEquals(WifiIdentity(), WifiIdentity.identify(api, true) { error("Unexpected name read") })
        }
        for (api in listOf(28, 30, 31)) {
            assertEquals(WifiIdentity(true, "A"), WifiIdentity.identify(api, true) { "A" })
        }
    }

    @Test fun redactedAndEmptyNamesAreUnknown() {
        for (raw in listOf(null, "", "\"\"", "<unknown ssid>", "\"<unknown ssid>\"")) {
            assertNull(normalizeWifiName(raw))
        }
        assertEquals(" Café ", normalizeWifiName("\" Café \""))
    }

    @Test fun legacyAssociationMustAgreeWithSelectedConnectedNetwork() {
        assertEquals(" Café ", legacyWifiName(true, " Café ", "\" Café \""))
        assertNull(legacyWifiName(true, "other", "\" Café \""))
        assertNull(legacyWifiName(false, " Café ", "\" Café \""))
        assertNull(legacyWifiName(true, "<unknown ssid>", "<unknown ssid>"))
    }

    @Test fun physicalGenerationChangesOnlyOnHandoverOrLoss() {
        val tracker = PhysicalGeneration<String>()
        assertFalse(tracker.moveTo(null))
        assertTrue(tracker.moveTo("first"))
        val initial = tracker.value
        assertFalse(tracker.moveTo("first"))
        assertEquals(initial, tracker.value)
        assertTrue(tracker.moveTo("second"))
        assertTrue(tracker.moveTo(null))
        assertFalse(tracker.moveTo(null))
        assertTrue(tracker.moveTo("second"))
        assertEquals(initial + 3, tracker.value)
    }

    @Test fun permissionRefreshCannotPairAPendingCandidateWithTheOldGeneration() {
        val tracker = PhysicalGeneration<String>()
        tracker.moveTo("old")
        assertEquals("old", tracker.confirmed("old"))
        assertNull(tracker.confirmed("pending"))
        assertNull(tracker.confirmed(null))
        tracker.moveTo("pending")
        assertEquals("pending", tracker.confirmed("pending"))
        assertNull(tracker.confirmed("old"))
    }

    @Test fun stoppedCallbacksStayInvalidAfterRestart() {
        val generations = NetworkCallbackGeneration()
        val first = generations.start()
        assertTrue(generations.accepts(first))
        generations.stop()
        assertFalse(generations.accepts(first))
        val next = generations.start()
        assertFalse(generations.accepts(first))
        assertTrue(generations.accepts(next))
    }

    @Test fun dnsPrecedesRedialAndLinkChangesNeedNoSnapshotConsumer() {
        val events = mutableListOf<String>()
        val tracker = PhysicalGeneration<String> { events += "dns:$it" }
        fun change(network: String?, vararg dns: String) {
            tracker.publish(network, dns.toList()) { events += "network:$network" }
        }
        change("a", "first")
        change("a", "first")
        tracker.updateDns(listOf("second"))
        change("b", "third")
        change("c", "third")
        change(null)
        change(null)
        tracker.stop()
        change("a")
        assertEquals(listOf(
            "dns:[first]", "network:a", "dns:[second]", "dns:[third]", "network:b",
            "dns:[third]", "network:c", "dns:[]", "network:null", "dns:[]", "network:a",
        ), events)
    }

    @Test fun underlyingNetworkReplaysTheLatestSelectionOnlyWhileAttached() {
        val underlying = UnderlyingNetwork<String>()
        val events = mutableListOf<String?>()
        underlying.update("old")
        underlying.update("active")
        underlying.observe { events += it }
        underlying.update(null)
        underlying.observe(null)
        underlying.update("later")
        assertEquals(listOf("active", null), events)
    }
}

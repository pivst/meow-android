package io.github.madeye.meow.bg

import java.net.Inet6Address
import java.net.InetAddress
import org.junit.Assert.*
import org.junit.Test

class WifiIdentityTest {
    @Test fun wifiDnsExcludesTheVpnServerIncludingMappedAddresses() {
        val vpn = InetAddress.getByName(VpnService.VPN_DNS_SERVER)
        val mapped = ByteArray(10) + byteArrayOf(-1, -1) + vpn.address
        assertFalse(usableWifiDnsServer(vpn))
        assertFalse(usableWifiDnsServer(Inet6Address.getByAddress(null, mapped, 0)))
        assertTrue(usableWifiDnsServer(InetAddress.getByName("172.19.0.53")))
        assertTrue(usableWifiDnsServer(InetAddress.getByName("fe80::53")))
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
}

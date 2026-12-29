package io.github.madeye.meow.preference

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.WifiIdentity
import io.github.madeye.meow.bg.WifiModeController
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class WifiModeStoreTest {
    @Test fun wifiDnsRequiresSupportedApiAndCurrentDirectMatch() {
        val config = WifiModeConfig(true, listOf(WifiModeRule("Home", "direct", "wifi")))
        val state = WifiModeState(config = config, generation = 1, wifi = true, ssid = "Home", mode = RouteMode.Direct)
        assertEquals(41L, state.dnsHandle(29, 41))
        assertEquals(0L, state.dnsHandle(28, 41))
        assertEquals(0L, state.copy(ssid = null).dnsHandle(29, 41))
        assertEquals(0L, state.copy(mode = RouteMode.Rule).dnsHandle(29, 41))
        assertEquals(0L, state.copy(config = config.copy(enabled = false)).dnsHandle(29, 41))
        assertNull(state.privateDnsNote(29))
        val named = state.copy(privateDnsProvider = "private.test")
        assertEquals("private.test", named.privateDnsNote(29))
        assertNull(named.privateDnsNote(28))
    }

    @get:Rule val folder = TemporaryFolder()

    @Test fun readsProvisionedRulesAndPreservesDnsOnEditAndReload() {
        val file = folder.newFile("wifi_modes.json")
        file.writeText("""{"enabled":true,"rules":[{"ssid":" HomeNet ","mode":"direct","dns":"wifi"},{"ssid":"Café Lumen","mode":"rule"}]}""")
        val writer = WifiModeStore(file)
        val reader = WifiModeStore(file)
        val existing = reader.load()
        assertTrue(existing.enabled)
        assertNull(existing.find("HomeNet"))
        assertEquals("wifi", existing.find(" HomeNet ")?.dns)
        assertEquals("profile", existing.find("Café Lumen")?.dns)
        val changed = existing.copy(rules = existing.rules.map { it.copy(mode = RouteMode.Global.wire) })
        writer.save(changed)
        assertEquals(changed, reader.load())
        assertEquals("wifi", reader.load().find(" HomeNet ")?.dns)
        assertEquals(listOf("wifi_modes.json"), file.parentFile?.list()?.toList())
    }

    @Test fun importsLegacyPathAndPrefersDeviceProtectedSnapshot() {
        val current = folder.newFolder("device-protected", "no_backup").resolve("wifi_modes.json")
        val legacy = folder.newFolder("credential-protected", "no_backup").resolve("wifi_modes.json")
        // The existing store omits dns for profile rules and preserves exact names.
        val oldJson = """{"enabled":true,"rules":[{"ssid":" HomeNet ","mode":"direct","dns":"wifi"},{"ssid":"Café Lumen","mode":"rule"},{"ssid":"Office","mode":"global","dns":"profile"}]}"""
        legacy.writeText(oldJson)
        val store = WifiModeStore(current, legacy)
        val provisioned = store.load()
        assertTrue(provisioned.enabled)
        assertTrue(provisioned.find(" HomeNet ")!!.usesWifiDns)
        assertNull(provisioned.find("HomeNet"))
        assertEquals("profile", provisioned.find("Café Lumen")?.dns)
        assertEquals(RouteMode.Global, provisioned.find("Office")?.routeMode)
        assertFalse(current.exists())
        store.migrate()
        assertEquals(provisioned, WifiModeStore(current).load())
        assertEquals(oldJson, legacy.readText())
        store.save(provisioned.copy(enabled = false))
        store.migrate()
        assertFalse(store.load().enabled)
        assertEquals("wifi", store.load().find(" HomeNet ")?.dns)
        assertEquals(oldJson, legacy.readText())
    }

    @Test fun upgradeKeepsCurrentRulesAndMigratesOnlyTheLegacyDefault() {
        val protected = folder.newFolder("protected", "no_backup")
        val rules = protected.resolve("wifi_modes.json")
        val json = """{"enabled":true,"rules":[{"ssid":" A ","mode":"direct","dns":"wifi"},{"ssid":"B","mode":"rule","dns":"profile"}]}"""
        rules.writeText(json)
        val config = WifiModeStore(rules)
        val old = folder.newFolder("app", "no_backup").resolve("route_mode")
        val current = protected.resolve("route_mode")
        val defaults = RouteModeStore(current, old)
        defaults.migrate()
        assertNull(defaults.load())
        old.writeText("global")
        assertEquals(RouteMode.Global, defaults.load())
        defaults.migrate()
        config.migrate()
        assertEquals(RouteMode.Global, RouteModeStore(current).load())
        assertTrue(config.load().enabled)
        assertTrue(config.load().find(" A ")!!.usesWifiDns)
        assertEquals(RouteMode.Rule, config.load().find("B")?.routeMode)
        assertEquals(json, rules.readText())
        defaults.save(null)
        defaults.migrate()
        assertNull(RouteModeStore(current, old).load())
        assertEquals("global", old.readText())
    }

    @Test fun invalidFilesFallBackAndInvalidSaveKeepsLastSnapshot() {
        val file = folder.newFile("wifi_modes.json")
        val store = WifiModeStore(file)
        file.writeText("{broken")
        assertEquals(WifiModeConfig(), store.load())
        val saved = WifiModeConfig(true, listOf(WifiModeRule("A", "rule")))
        store.save(saved)
        assertThrows(IllegalArgumentException::class.java) { store.save(saved.copy(rules = saved.rules + saved.rules)) }
        assertEquals(saved, store.load())
    }

    @Test fun namesUseExactUtf8Bytes() {
        assertTrue(WifiModeRule.validName("网".repeat(10) + "  "))
        assertFalse(WifiModeRule.validName("网".repeat(11)))
        assertTrue(WifiModeRule.validName("  "))
        assertFalse(WifiModeRule.validName("<unknown ssid>"))
        assertFalse(WifiModeRule.validName(""))
        assertFalse(WifiModeRule.validName("\uD800"))
    }

    @Test fun temporaryPicksAndSnapshotRevisionsNeverReachEitherStore() {
        val file = folder.newFile("wifi_modes.json")
        val rules = """{"enabled":true,"rules":[{"ssid":"A","mode":"direct","dns":"wifi"}]}"""
        file.writeText(rules)
        val route = folder.newFile("route_mode").apply { writeText("rule") }
        val modes = WifiModeStore(file)
        val defaults = RouteModeStore(route)
        val controller = WifiModeController(modes.load(), modes::save, 29, 123, defaults::save)
        controller.network(WifiIdentity(true, null), 1)
        controller.execute(controller.state(RouteMode.Rule).select(RouteMode.Direct), RouteMode.Rule)
        val shown = controller.state(RouteMode.Rule)
        assertEquals(RouteMode.Direct, shown.overrideMode)
        assertEquals(0L, shown.dnsHandle(29, 42))
        assertEquals("rule", route.readText())
        assertEquals(rules, file.readText())
        controller.execute(shown.setAsDefault(), RouteMode.Rule)
        assertEquals("direct", route.readText())
        assertEquals(rules, file.readText())
    }
}

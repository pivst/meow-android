package io.github.madeye.meow.bg

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.api.RouteMode.Direct
import io.github.madeye.meow.api.RouteMode.Global
import io.github.madeye.meow.api.RouteMode.Rule
import io.github.madeye.meow.core.R
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeCommand.Configure
import io.github.madeye.meow.preference.WifiModeCommand.SetRule
import io.github.madeye.meow.preference.WifiModeCommand.Result
import io.github.madeye.meow.preference.WifiModeConfig
import io.github.madeye.meow.preference.WifiModeRule
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.preference.WifiModeState.Dns
import java.io.IOException
import kotlinx.serialization.json.Json
import org.junit.Assert.*
import org.junit.Test

class WifiModeControllerTest {

    private var default: RouteMode? = Rule
    private var defaultWrites = 0
    private var failDefaultWrite = false
    private var saved = WifiModeConfig(true, listOf(WifiModeRule("Home", "direct", "wifi")))
    private val controller = WifiModeController(saved, { saved = it }, api = 29) {
        if (failDefaultWrite) throw IOException("Cannot write the default")
        default = it
        defaultWrites++
    }
    private val state get() = controller.state(default ?: Rule)
    private fun execute(command: WifiModeCommand) =
        controller.execute(Json.decodeFromString<WifiModeCommand>(Json.encodeToString(command)), default ?: Rule)
    private fun select(mode: RouteMode) = execute(state.select(mode))
    private fun join(name: String?, generation: Long = 1) = controller.network(WifiIdentity(true, name), generation)

    @Test fun revocationOnlyTargetsActiveAuthority() {
        join("Home")
        assertTrue(Configure(state.target, enabled = false).revokesRule())
        assertTrue(SetRule(state.target, "Home", null).revokesRule())
        assertFalse(SetRule(state.target, "Away", null).revokesRule())
        assertFalse(SetRule(state.target, "Home", Direct, "profile").revokesRule())
        assertFalse(WifiModeCommand.Refresh.revokesRule())
        val old = state.select(Direct)
        controller.network(WifiIdentity(), null)
        join("Home")
        assertEquals(Result.Failed, execute(old))
    }

    @Test fun temporaryDirectOnUnnamedWifiThenMobile() {
        join(null)
        assertEquals(Result.Applied, select(Direct))
        assertEquals(41L, state.pinHandle(41))
        assertEquals(0L, state.dnsHandle(29, 41))
        controller.network(WifiIdentity(), 2)
        assertEquals(Rule, state.mode)
        assertEquals(0L, state.pinHandle(42))
        select(Direct)
        assertEquals(0L, state.pinHandle(42))
        default = Direct
        join("Away", 3)
        assertEquals(0L, state.pinHandle(43))
        join("Home", 4)
        assertEquals(44L, state.pinHandle(44))
        assertEquals(0L, state.dnsHandle(28, 44))
        select(Global)
        assertEquals(0L, state.pinHandle(44))
    }

    @Test fun home_scope_and_status() {
        join("Home")
        fun current(servers: Boolean, running: Boolean = true, success: Boolean = true): WifiModeState {
            val shown = state.copy(engineRunning = running, modeApplied = success)
            val status = shown.dnsStatus(shown.dnsHandle(29, 41) != 0L, servers)
            return Json.decodeFromString(Json.encodeToString(shown.copy(dns = status)))
        }
        assertEquals(Dns.Off, current(true, running = false).dns)
        assertEquals(Dns.Waiting, current(false).dns)
        val active = current(true)
        assertEquals(Dns.Active, active.dns)
        assertEquals(Dns.Failed, current(true, success = false).dns)
        val summary = active.routingStatus { it.toString() }
        assertFalse(summary.contains("Home"))
        assertNotEquals(summary, current(false).routingStatus { it.toString() })
        controller.network(WifiIdentity(), null)
        assertEquals(Dns.Off, current(true).dns)
        join(null)
        select(Direct)
        assertEquals(Dns.Off, current(true).dns)
        assertEquals(0, defaultWrites)
        assertNotEquals(summary, current(true).routingStatus { it.toString() })
        execute(Configure(state.target, enabled = false))
        assertEquals(Dns.Off, current(true).dns)
    }

    @Test fun routingStatusOmitsInactiveDnsAndNamesSwitchFailure() {
        val running = WifiModeState(engineRunning = true)
        fun WifiModeState.parts() = routingStatus(Int::toString).split(" · ").map(String::toInt)
        assertEquals(listOf(R.string.routing_rule, R.string.routing_profile), running.parts())
        assertEquals(listOf(R.string.routing_rule, R.string.routing_switch_failed),
            running.copy(modeApplied = false).parts())
        assertEquals(listOf(R.string.routing_global, R.string.routing_dashboard),
            running.copy(mode = Global).parts())
        assertEquals(R.string.routing_stopped, running.copy(engineRunning = false).parts().last())
    }

    @Test fun unnamedDirectIsTemporaryWithProfileDns() {
        join(null)
        assertEquals(Result.Applied, select(Direct))
        assertEquals(0, defaultWrites)
        assertEquals(Direct, state.overrideMode)
        assertEquals(0L, state.dnsHandle(29, 42))
        assertEquals(Rule, default)
    }

    @Test fun effectiveModeResolvesRememberedOverrideDefaultUnknownCellularAndDisabled() {
        assertEquals(Rule, state.mode)
        join("Home")
        assertEquals(Direct, state.mode)
        select(Global)
        assertEquals(Global, state.mode)
        assertEquals(0, defaultWrites)
        join(normalizeWifiName("<unknown ssid>"))
        assertEquals(Rule, state.mode)
        join("Home")
        assertEquals(Direct, state.mode)
        controller.network(WifiIdentity(), 2)
        assertEquals(Rule, state.mode)
        execute(Configure(state.target, enabled = false))
        join("Home")
        assertEquals(Rule, state.mode)
        select(Global)
        assertEquals(1, defaultWrites)
        assertEquals(Direct, saved.find("Home")?.routeMode)
    }

    @Test fun overrideSurvivesCapabilityNoiseAndExpiresOnIdentityChangeOrVpnStop() {
        join("Home")
        select(Global)
        execute(WifiModeCommand.Refresh)
        join("Home")
        assertEquals(Global, state.overrideMode)
        join("Office")
        assertNull(state.overrideMode)
        join("Home")
        select(Global)
        val remember = state.remember()
        controller.stop()
        assertEquals(Result.Failed, execute(remember))
        assertNull(state.overrideMode)
        assertEquals(Direct, state.mode)
    }

    @Test fun rememberOnlyWritesTheNetworkAndAnUnsetDefaultStillFollowsTheProfile() {
        default = null
        join("Office")
        assertEquals(Result.Applied, execute(state.remember()))
        assertEquals(0, defaultWrites)
        assertEquals(Rule, saved.find("Office")?.routeMode)
        controller.network(WifiIdentity(), 2)
        assertEquals(Global, controller.state(Global).mode)
    }

    @Test fun defaultCanFollowProfileWithoutChangingTheCurrentRule() {
        join("Home")
        execute(Configure(state.target, Global))
        assertEquals(Global, default)
        assertEquals(Direct, state.mode)
        execute(Configure(state.target))
        assertNull(default)
        assertEquals(Direct, state.mode)
        join(null)
        assertEquals(Rule, state.mode)
    }

    @Test fun sameNameOnANewPhysicalNetworkExpiresOverridesAndOldCommands() {
        controller.network(WifiIdentity(true, "Home"), 1)
        select(Global)
        val remember = state.remember()
        val pick = state.select(Rule)
        assertEquals(Direct, saved.find("Home")?.routeMode)
        join("Home", 2)
        assertEquals(Direct, state.mode)
        assertEquals(Result.Failed, execute(remember))
        assertEquals(Result.Failed, execute(pick))
        assertEquals(Direct, state.mode)
    }

    @Test fun failedDefaultWriteDoesNotPersistANetworkRule() {
        execute(Configure(state.target, enabled = false))
        failDefaultWrite = true
        assertThrows(IOException::class.java) { select(Global) }
        assertEquals(Rule, state.mode)
        assertNull(saved.find("Office"))
    }

    @Test fun staleRememberCommandAfterHandoverChangesNothing() {
        join("Café")
        select(Global)
        val remember = state.remember()
        join("Office")
        select(Direct)
        val before = state
        val beforeConfig = saved
        val beforeWrites = defaultWrites

        assertEquals(Result.Failed, execute(remember))
        assertEquals(before, state)
        assertEquals(beforeConfig, saved)
        assertEquals(beforeWrites, defaultWrites)
        assertEquals(Rule, default)
    }

    @Test fun connectedCardRememberKeepsTheCurrentDefault() {
        join("Café")
        select(Global)
        assertEquals(Result.Applied, execute(state.remember()))
        assertEquals(Global, saved.find("Café")?.routeMode)
        assertEquals(Rule, default)
        assertEquals(0, defaultWrites)
    }

    @Test fun rememberPersistsAcrossReconnectAndForgetRestoresDefault() {
        default = null
        join("Home")
        select(Global)
        select(Direct)
        assertNull(state.overrideMode)
        select(Global)
        assertEquals(Result.Applied, execute(state.remember()))
        assertEquals(Global, saved.find("Home")?.routeMode)
        assertEquals("wifi", saved.find("Home")?.dns)
        assertNull(state.overrideMode)
        assertNull(default)
        assertEquals(0, defaultWrites)
        join("Home", 2)
        assertEquals(Global, state.mode)
        select(Direct)
        val pending = state.select(Global)
        execute(SetRule(state.target, "Home", null))
        assertEquals(Result.Failed, execute(pending))
        assertEquals(0, defaultWrites)
        assertEquals(Rule, state.mode)
        assertNull(saved.find("Home"))
        assertNull(state.overrideMode)
    }

    @Test fun addAndEditByExactNameKeepSpaces() {
        val add = SetRule(state.target, " Home ", Global, create = true)
        assertEquals(Result.Applied, execute(add))
        assertEquals(Result.Failed, execute(add))
        assertEquals(Result.Duplicate, execute(add.copy(target = state.target)))
        assertEquals(Result.InvalidName, execute(add.copy(target = state.target, ssid = "网".repeat(11))))
        join(" Home ")
        assertEquals(Global, state.mode)
        execute(SetRule(state.target, " Home ", Rule))
        assertEquals(Rule, state.mode)
        assertEquals(Direct, saved.find("Home")?.routeMode)
    }

    @Test fun pendingAndLossRejectPicksAndInvalidateTheOldScreenEvenOnReturnToA() {
        assertFalse(state.canSelect)
        assertEquals(Result.Failed, select(Direct))
        controller.network(WifiIdentity(), 5)
        assertTrue(state.canSelect)
        assertEquals(Result.Applied, select(Direct))
        val pick = state.select(Global)
        val promote = state.setAsDefault()
        controller.network(WifiIdentity(), null)
        assertFalse(state.canSelect)
        assertNull(state.overrideMode)
        val pending = state.select(Direct)
        assertEquals(Result.Failed, execute(pending))
        controller.network(WifiIdentity(), 5)
        for (stale in listOf(pending, pick, promote)) assertEquals(Result.Failed, execute(stale))
        assertEquals(Rule, state.mode)
        assertEquals(0, defaultWrites)
        join("Home", 6)
        select(Global)
        controller.network(WifiIdentity(), null)
        assertNull(state.matched)
        assertEquals(Rule, state.mode)
    }

    @Test fun mobileAndUnrememberedPicksResetToTheBaselineWithoutSaving() {
        controller.network(WifiIdentity(), 2)
        select(Direct)
        assertEquals(Direct, state.mode)
        assertEquals(0L, state.dnsHandle(29, 41))
        assertEquals(Result.Applied, execute(state.select(null)))
        assertNull(state.overrideMode)
        join("Cafe", 3)
        select(Direct)
        assertEquals(Direct, state.overrideMode)
        select(Rule)
        assertNull(state.overrideMode)
        assertEquals(0, defaultWrites)
        assertNull(saved.find("Cafe"))
    }

    @Test fun eachPartOfTheRenderedTargetIsCheckedInTheWriter() {
        join("Home")
        val shown = state
        val tap = shown.select(Global)
        val target = tap.target
        for (different in listOf(
            target.copy(enabled = false),
            target.copy(generation = 2),
            target.copy(rule = target.rule!!.copy(dns = "profile")),
            target.copy(revision = target.revision + 1),
            target.copy(defaultMode = Direct),
        )) {
            assertEquals(Result.Failed, execute(tap.copy(target = different)))
            assertEquals(shown, state)
        }
    }

    @Test fun toggleAndConfigRoundTripsInvalidateOldTaps() {
        join("Office")
        select(Direct)
        val old = state
        execute(Configure(state.target, enabled = false))
        assertNull(state.overrideMode)
        val off = state.select(Global)
        execute(Configure(state.target, enabled = true))
        assertEquals(Result.Failed, execute(off))
        assertEquals(Result.Failed, execute(old.select(Direct)))
        assertEquals(Result.Failed, execute(old.remember("wifi")))
        assertEquals(0, defaultWrites)
        val beforeEdit = state.select(Direct)
        val oldDefault = Configure(state.target, Direct)
        execute(SetRule(state.target, "Home", Global))
        execute(SetRule(state.target, "Home", Direct))
        assertEquals(Result.Failed, execute(beforeEdit))
        assertEquals(Result.Failed, execute(oldDefault))
        val beforeDefault = state.select(Global)
        execute(Configure(state.target, Global))
        execute(Configure(state.target, Rule))
        assertEquals(Result.Failed, execute(beforeDefault))
    }

    @Test fun changesToThisRuleExpirePicksAndRejectOldScreensIncludingDnsEdits() {
        join("Home")
        select(Global)
        execute(SetRule(state.target, "Other", Rule, create = true))
        assertEquals(Global, state.overrideMode)
        val before = state
        execute(SetRule(state.target, "Home", Direct, "profile"))
        assertEquals(Result.Failed, execute(before.select(Rule)))
        assertEquals(Result.Failed, execute(before.remember()))
        assertNull(state.overrideMode)
        assertEquals(0L, state.dnsHandle(29, 41))
        select(Global)
        val stale = state.select(Rule)
        execute(SetRule(state.target, "Home", Rule))
        assertEquals(Result.Failed, execute(stale))
        assertEquals(Rule, state.mode)
        assertNull(state.overrideMode)
    }

    @Test fun picksWhileStoppedSurviveStartButNeverStopOrRestart() {
        join("Cafe")
        assertFalse(state.engineRunning)
        select(Direct)
        val stopped = state
        // Attachment reconciles the same network against the running profile.
        join("Cafe")
        assertEquals(Direct, controller.state(Global).mode)
        controller.stop()
        assertEquals(Result.Failed, execute(stopped.remember("wifi")))
        assertEquals(Result.Failed, execute(stopped.select(Direct)))
        join("Cafe")
        assertEquals(Rule, state.mode)
        assertNull(state.overrideMode)
        select(Global)
        assertEquals(Global, state.mode)
        assertEquals(0, defaultWrites)
    }

    @Test fun promotionOnlySavesTheDisplayedTemporaryModeAndOnlyAfterSuccess() {
        join(null)
        select(Direct)
        val command = state.setAsDefault()
        failDefaultWrite = true
        val before = state
        assertThrows(IOException::class.java) { execute(command) }
        assertEquals(before, state)
        failDefaultWrite = false
        select(Global)
        assertEquals(Result.Failed, execute(command))
        assertEquals(Result.Applied, execute(state.setAsDefault()))
        assertEquals(Global, default)
        assertNull(state.overrideMode)
        assertEquals(1, defaultWrites)
    }

    @Test fun rememberFailureKeepsThePickAndExistingRule() {
        val failing = WifiModeController(saved, { throw IOException() }, api = 29) { fail() }
        failing.network(WifiIdentity(true, "Home"), 1)
        failing.execute(failing.state(Rule).select(Global), Rule)
        val shown = failing.state(Rule)
        assertThrows(IOException::class.java) { failing.execute(shown.remember(), Rule) }
        assertEquals(shown, failing.state(Rule))
        assertEquals(Global, shown.mode)
        assertTrue(shown.matched!!.usesWifiDns)
    }

    @Test fun directRememberPreservesStoredDnsAndTemporaryDirectDoesNotActivateLatentWifiDns() {
        join("Home")
        assertEquals(42L, state.dnsHandle(29, 42))
        select(Global)
        assertEquals(0L, state.dnsHandle(29, 42))
        execute(state.remember())
        select(Direct)
        assertEquals(0L, state.dnsHandle(29, 42))
        assertEquals(Result.Applied, execute(state.remember()))
        assertEquals(42L, state.dnsHandle(29, 42))
        join("New")
        select(Direct)
        assertEquals(Result.Applied, execute(state.remember("profile")))
        assertEquals("profile", saved.find("New")?.dns)
        join("Next")
        select(Direct)
        assertEquals(Result.Applied, execute(state.remember("wifi")))
        assertEquals(42L, state.dnsHandle(29, 42))
    }

    @Test fun unsupportedApiEditsDefaultAndApi28RemembersWithProfileDns() {
        val old = WifiModeController(saved, { fail() }, api = 27) { default = it }
        assertFalse(old.state(Rule).config.enabled)
        assertEquals(Result.Applied, old.execute(old.state(Rule).select(Global), Rule))
        assertEquals(Global, default)
        val pie = WifiModeController(saved, { saved = it }, api = 28) { fail() }
        pie.network(WifiIdentity(true, "Cafe"), 1)
        pie.execute(pie.state(Rule).select(Direct), Rule)
        val shown = pie.state(Rule)
        assertEquals(Result.Failed, pie.execute(shown.remember("wifi"), Rule))
        assertEquals(Result.Applied, pie.execute(shown.remember(), Rule))
        assertEquals("profile", saved.find("Cafe")?.dns)
    }
}

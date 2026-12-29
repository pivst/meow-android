package io.github.madeye.meow.ui.screens.networks

import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.ui.test.assertContentDescriptionEquals
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsOff
import androidx.compose.ui.test.assertIsOn
import androidx.compose.ui.test.assertIsSelected
import androidx.compose.ui.test.hasAnyAncestor
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextInput
import androidx.test.filters.SdkSuppress
import androidx.test.platform.app.InstrumentationRegistry
import io.github.madeye.meow.R
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.WifiIdentity
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeConfig
import io.github.madeye.meow.preference.WifiModeRule
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.ui.screens.home.HomeUiState
import io.github.madeye.meow.ui.screens.home.StatusCard
import io.github.madeye.meow.ui.theme.MeowTheme
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

class WifiModesUiTest {
    @get:Rule val compose = createComposeRule()
    private val context get() = InstrumentationRegistry.getInstrumentation().targetContext
    private val rule = WifiModeRule("HomeNet", "direct")
    private val connected = WifiModeState(
        config = WifiModeConfig(true, listOf(rule)),
        wifi = true, ssid = rule.ssid, mode = RouteMode.Direct, generation = 1, revision = 7,
    )

    private fun home(
        state: WifiModeState,
        select: (RouteMode) -> Unit = {},
        networks: () -> Unit = {},
        action: (WifiModeCommand) -> Unit = {},
        fix: () -> Unit = {},
    ) {
        compose.setContent {
            MeowTheme {
                StatusCard(HomeUiState(wifiMode = state), {}, select, networks, action, fix)
            }
        }
    }

    @Test fun waitingShowsAppliedStatusAndAnEditorEvenForALongName() {
        var opened = false
        val ssid = "A".repeat(32)
        val shown = connected.copy(ssid = ssid, config = WifiModeConfig(true, listOf(rule.copy(ssid = ssid, dns = "wifi"))),
            engineRunning = true, dns = WifiModeState.Dns.Waiting)
        home(shown, networks = { opened = true })
        compose.onNodeWithText(shown.routingStatus(context::getString)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_fix)).performClick()
        compose.runOnIdle { assertTrue(opened) }
    }

    @Test fun rememberedRowOpensNetworksAndModeRemainsEnabled() {
        var opened = false
        var selected: RouteMode? = null
        home(connected, select = { selected = it }, networks = { opened = true })
        compose.onNodeWithTag("route_mode_direct").assertIsSelected()
        compose.onNodeWithTag("route_mode_rule").assertIsEnabled().performClick()
        compose.onNodeWithText("HomeNet").assertExists()
        compose.onNodeWithTag("wifi_home_context").performClick()
        compose.runOnIdle {
            assertTrue(opened)
            assertEquals(RouteMode.Rule, selected)
        }
    }

    @Test fun overrideOffersResetAndRemember() {
        var remembered = false
        home(connected.copy(mode = RouteMode.Rule, overrideMode = RouteMode.Rule), action = { remembered = it is WifiModeCommand.SetRule })
        compose.onNodeWithTag("route_mode_rule").assertIsSelected()
        compose.onNodeWithText(text(R.string.wifi_until_change)).assertExists()
        compose.onNodeWithTag("wifi_reset").assertIsEnabled().assertContentDescriptionEquals(text(R.string.wifi_reset_label))
        compose.onNodeWithText(text(R.string.wifi_remember)).performClick()
        compose.runOnIdle { assertTrue(remembered) }
    }

    @Test fun newNetworkShowsDefaultAndOffersExplicitRemember() {
        var remembered = false
        home(connected.copy(ssid = "Café Lumen", mode = RouteMode.Rule), action = { remembered = it is WifiModeCommand.SetRule })
        compose.onNodeWithText("Café Lumen").assertExists()
        compose.onNodeWithText(text(R.string.wifi_remember)).performClick()
        compose.runOnIdle { assertTrue(remembered) }
    }

    @Test fun locationUnavailableOffersFixAndLeavesTemporaryPickerEnabled() {
        var fixed = false
        home(connected.copy(ssid = null, mode = RouteMode.Rule, access = WifiIdentity.Access.LocationOff), fix = { fixed = true })
        compose.onNodeWithText(text(R.string.wifi_location_off)).assertExists()
        compose.onNodeWithTag("route_mode_rule").assertIsSelected()
        compose.onNodeWithTag("route_mode_global").assertIsEnabled()
        compose.onNodeWithText(text(R.string.wifi_fix)).performClick()
        compose.runOnIdle { assertTrue(fixed) }
    }

    @Test fun pendingDisablesPickerAndHidesActions() {
        home(connected.copy(generation = null, ssid = null, wifi = false, mode = RouteMode.Rule))
        compose.onNodeWithTag("route_mode_direct").assertIsNotEnabled()
        compose.onNodeWithTag("wifi_home_context").assertDoesNotExist()
    }

    @Test fun mobileShowsDefaultWithoutActions() {
        home(connected.copy(ssid = null, wifi = false, defaultMode = RouteMode.Direct))
        compose.onNodeWithText(text(R.string.wifi_mobile)).assertExists()
        compose.onNodeWithTag("wifi_remember").assertDoesNotExist()
        compose.onNodeWithTag("wifi_set_default").assertDoesNotExist()
    }

    @Test fun directOnUnnamedWifiNeedsConfirmationAndCanReset() {
        val shown = connected.copy(ssid = null, overrideMode = RouteMode.Direct)
        val commands = mutableListOf<WifiModeCommand>()
        home(shown, action = { commands.add(it) })
        compose.onNodeWithTag("wifi_remember").assertDoesNotExist()
        compose.onNodeWithTag("wifi_reset").performClick()
        compose.runOnIdle { assertEquals(listOf(shown.select(null)), commands) }
        compose.onNodeWithTag("wifi_set_default").performClick()
        compose.onNodeWithText(text(R.string.wifi_default_direct_warning)).assertExists()
        compose.onNodeWithText(text(R.string.common_cancel)).performClick()
        compose.runOnIdle { assertEquals(1, commands.size) }
        compose.onNodeWithTag("wifi_set_default").performClick()
        compose.runOnIdle { assertEquals(1, commands.size) }
        compose.onNodeWithTag("wifi_confirm_default").performClick()
        compose.runOnIdle { assertEquals(listOf(shown.select(null), shown.setAsDefault()), commands) }
    }

    @Test fun globalOnMobileCanBecomeDefaultWithoutConfirmation() {
        val shown = connected.copy(ssid = null, wifi = false, mode = RouteMode.Global, overrideMode = RouteMode.Global)
        var command: WifiModeCommand? = null
        home(shown, action = { command = it })
        compose.onNodeWithTag("wifi_set_default").performClick()
        compose.runOnIdle { assertEquals(shown.setAsDefault(), command) }
    }

    @SdkSuppress(minSdkVersion = 29)
    @Test fun directRememberDefaultsToWifiDnsAndCanOptOut() {
        val shown = connected.copy(ssid = "Cafe", overrideMode = RouteMode.Direct)
        var command: WifiModeCommand? = null
        home(shown, action = { command = it })
        compose.onNodeWithTag("wifi_remember").performClick()
        compose.onNodeWithText(text(R.string.wifi_direct_here, "Cafe")).assertExists()
        compose.onNodeWithText(text(R.string.wifi_dns_notice)).assertExists()
        compose.onNodeWithTag("wifi_dns_switch").assertIsOn().performClick()
        compose.runOnIdle { assertNull(command) }
        compose.onNodeWithTag("wifi_confirm_remember").performClick()
        compose.runOnIdle { assertEquals(shown.remember("profile"), command) }
    }

    @SdkSuppress(minSdkVersion = 29)
    @Test fun directRememberUsesExistingProfileDnsChoice() {
        val shown = connected.copy(config = WifiModeConfig(true, listOf(rule.copy(mode = "rule"))),
            overrideMode = RouteMode.Direct)
        home(shown)
        compose.onNodeWithTag("wifi_remember").performClick()
        compose.onNodeWithTag("wifi_dns_switch").assertIsOff()
    }

    @SdkSuppress(minSdkVersion = 28, maxSdkVersion = 28)
    @Test fun pieRemembersDirectWithoutDnsSwitch() {
        val shown = connected.copy(ssid = "Cafe", overrideMode = RouteMode.Direct)
        var command: WifiModeCommand? = null
        home(shown, action = { command = it })
        compose.onNodeWithTag("wifi_remember").performClick()
        compose.onNodeWithTag("wifi_dns_switch").assertDoesNotExist()
        compose.runOnIdle { assertEquals(shown.remember(), command) }
    }

    @SdkSuppress(minSdkVersion = 29)
    @Test fun connectedDirectUsesTheSameSheetButAddingByNameDefaultsToProfileDns() {
        val shown = connected.copy(ssid = "Cafe", defaultMode = RouteMode.Direct)
        var command: WifiModeCommand? = null
        compose.setContent {
            MeowTheme {
                NetworksScreen(shown, PaddingValues(), onRemember = { command = it }) {
                    WifiModeCommand.Result.Applied
                }
            }
        }
        compose.onNodeWithTag("wifi_remember").performClick()
        compose.onNodeWithTag("wifi_dns_switch").assertIsOn()
        compose.onNodeWithTag("wifi_confirm_remember").performClick()
        compose.runOnIdle { assertEquals(shown.remember("wifi"), command) }
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasText(text(R.string.wifi_add)))
        compose.onNodeWithText(text(R.string.wifi_add)).performClick()
        compose.onNodeWithTag("wifi_dns_switch").assertIsOff()
    }

    @Test fun directDefaultStaysVisibleOnNetworks() {
        compose.setContent {
            MeowTheme {
                NetworksScreen(connected.copy(defaultMode = RouteMode.Direct), PaddingValues(), onRemember = {}) {
                    WifiModeCommand.Result.Applied
                }
            }
        }
        val warning = text(R.string.wifi_default_direct_warning)
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasText(warning))
        compose.onNodeWithText(warning).assertExists()
    }

    @Test fun networksConfirmsDirectAndExplainsItsScope() {
        var command: WifiModeCommand? = null
        compose.setContent {
            MeowTheme {
                NetworksScreen(connected.copy(followsProfile = false), PaddingValues(), onRemember = {}) {
                    command = it
                    WifiModeCommand.Result.Applied
                }
            }
        }
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasTestTag("route_mode_direct"))
        compose.onNodeWithTag("route_mode_direct").performClick()
        compose.onNodeWithText(text(R.string.wifi_default_direct_warning)).assertExists()
        compose.runOnIdle { assertNull(command) }
        compose.onNodeWithTag("wifi_confirm_default").performClick()
        compose.runOnIdle { assertEquals(WifiModeCommand.Configure(connected.target, RouteMode.Direct), command) }
    }

    @Test fun networksShowsConnectedOnceAndGroupsOtherRulesAndEditSheetCanForget() {
        var command: WifiModeCommand? = null
        val networks = connected.copy(config = connected.config.copy(rules = listOf(
            WifiModeRule("Office", "global"), rule, WifiModeRule("Mom's place", "direct"),
        )))
        compose.setContent {
            MeowTheme {
                NetworksScreen(networks, PaddingValues(), onRemember = {}) {
                    command = it
                    WifiModeCommand.Result.Applied
                }
            }
        }
        compose.onNodeWithText(text(R.string.wifi_switch_title)).assertExists()
        compose.onNodeWithTag("wifi_current").assertExists()
        val inRemembered = hasAnyAncestor(hasTestTag("wifi_remembered"))
        compose.onNode(inRemembered and hasText("Office")).assertExists()
        compose.onNode(inRemembered and hasText("Mom's place")).assertExists()
        compose.onNode(inRemembered and hasText("HomeNet")).assertDoesNotExist()
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasText(text(R.string.wifi_everywhere_detail)))
        compose.onNodeWithText(text(R.string.wifi_everywhere_detail)).assertExists()
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasText("HomeNet"))
        compose.onAllNodesWithText("HomeNet").assertCountEquals(1)
        compose.onNode(
            hasAnyAncestor(hasTestTag("wifi_current")) and hasText("HomeNet"),
        ).performClick()
        compose.onNodeWithTag("wifi_edit_sheet").assertExists()
        compose.onNode(
            hasAnyAncestor(hasTestTag("wifi_edit_sheet")) and hasText(text(R.string.wifi_connected_now)),
        ).assertExists()
        compose.onNodeWithText(text(R.string.wifi_mode_label)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_forget)).performClick()
        compose.runOnIdle {
            assertEquals(WifiModeCommand.SetRule(networks.target, "HomeNet", null), command)
        }
    }

    @Test fun unrememberedConnectedNetworkShowsRememberInsteadOfMode() {
        var remembered = false
        compose.setContent {
            MeowTheme {
                NetworksScreen(connected.copy(ssid = "Café Lumen", mode = RouteMode.Global), PaddingValues(),
                    onRemember = { remembered = true }) { WifiModeCommand.Result.Applied }
            }
        }
        val inCurrent = hasAnyAncestor(hasTestTag("wifi_current"))
        compose.onNode(inCurrent and hasText("Café Lumen")).assertExists()
        compose.onNode(inCurrent and hasText(text(R.string.route_mode_global))).assertDoesNotExist()
        compose.onNode(inCurrent and hasText(text(R.string.wifi_remember))).assertIsEnabled().performClick()
        compose.runOnIdle { assertTrue(remembered) }
    }

    @Test fun addSheetRejectsDupeAndSavesExactName() {
        var added: WifiModeCommand? = null
        compose.setContent {
            MeowTheme {
                NetworksScreen(connected, PaddingValues(), onRemember = {}) {
                    added = it
                    WifiModeCommand.Result.Applied
                }
            }
        }
        compose.onNodeWithTag("wifi_networks").performScrollToNode(hasText(text(R.string.wifi_add)))
        compose.onNodeWithText(text(R.string.wifi_add)).performClick()
        compose.onNodeWithTag("wifi_name").performTextInput("HomeNet")
        compose.onNodeWithText(text(R.string.wifi_done)).performClick()
        compose.onNodeWithText(text(R.string.wifi_name_duplicate)).assertExists()
        compose.onNodeWithTag("wifi_name").performTextInput(" ")
        compose.onNodeWithText(text(R.string.wifi_done)).performClick()
        compose.runOnIdle { assertEquals("HomeNet ", (added as? WifiModeCommand.SetRule)?.ssid) }
    }

    @Test fun permissionDisclosureShowsPrivacyPromisesAndActions() {
        var continued = false
        compose.setContent {
            MeowTheme { WifiPermissionSheet(onContinue = { continued = true }, onDismiss = {}) }
        }
        compose.onNodeWithText(text(R.string.wifi_permission_title)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_no_coordinates)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_no_scanning)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_local_only)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_not_now)).assertExists()
        compose.onNodeWithText(text(R.string.wifi_continue)).performClick()
        compose.runOnIdle { assertTrue(continued) }
    }

    private fun text(id: Int, vararg args: Any): String = context.getString(id, *args)
}

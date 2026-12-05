package io.github.madeye.meow.ui.screens.home

import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performClick
import io.github.madeye.meow.bg.BaseService
import io.github.madeye.meow.ui.theme.MeowTheme
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test

class HomeStartingTest {
    @get:Rule val compose = createComposeRule()

    @Test fun connectingCanCancelThroughTheDisconnectAction() {
        val toggles = mutableListOf<Boolean>()
        showStatus(BaseService.State.Connecting) { toggles.add(it) }

        compose.onNodeWithTag("vpn_switch").assertDoesNotExist()
        compose.onNodeWithTag("vpn_cancel").assertIsEnabled().performClick()
        compose.runOnIdle { assertEquals(listOf(false), toggles) }
    }

    @Test fun stoppingDoesNotOfferAConnectionAction() {
        showStatus(BaseService.State.Stopping) { error("unexpected connection action: $it") }

        compose.onNodeWithTag("vpn_switch").assertDoesNotExist()
        compose.onNodeWithTag("vpn_cancel").assertDoesNotExist()
    }

    private fun showStatus(state: BaseService.State, onToggle: (Boolean) -> Unit) {
        compose.setContent {
            MeowTheme {
                StatusCard(HomeUiState(state = state, hasProfile = true), onToggle, {})
            }
        }
    }
}

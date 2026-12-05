package io.github.madeye.meow.ui.screens.proxies

import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.unit.dp
import io.github.madeye.meow.bg.BaseService
import io.github.madeye.meow.ui.theme.MeowTheme
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test

class ProxyGroupsScreenTest {
    @get:Rule val compose = createComposeRule()

    @Test fun staleListKeepsSelectionAndOffersRetry() {
        var retries = 0
        showGroups(loadFailed = true, onRetry = { retries++ })

        compose.onNodeWithText("Selector · A").assertIsDisplayed()
        compose.onNodeWithTag("proxy_groups_feedback").assertIsDisplayed()
        compose.onNodeWithText("Retry").performClick()
        compose.runOnIdle { assertEquals(1, retries) }
    }

    @Test fun pendingGroupDisablesNodeSelectionAndShowsTheConfirmedPick() {
        showGroups(pending = true)

        compose.onNodeWithText("Selector · A").assertIsDisplayed()
        compose.onNodeWithText("B").assertIsNotEnabled()
    }

    private fun showGroups(
        loadFailed: Boolean = false,
        pending: Boolean = false,
        onRetry: () -> Unit = {},
    ) {
        compose.setContent {
            MeowTheme {
                ProxyGroupsScreen(
                    state = ProxyGroupsUiState(
                        state = BaseService.State.Connected,
                        hasProfile = true,
                        groups = listOf(
                            ProxyGroupUi("G", "Selector", "A", listOf(
                                ProxyNodeUi("B", "Direct", NodeDelay.Untested, false),
                            )),
                        ),
                        expandedGroup = "G",
                        loadFailed = loadFailed,
                        pendingGroups = if (pending) setOf("G") else emptySet(),
                    ),
                    contentPadding = PaddingValues(0.dp),
                    onToggleExpanded = {},
                    onSelectNode = { _, _ -> error("unexpected selection") },
                    onTestGroup = {},
                    onOpenNode = { _, _ -> },
                    onRetry = onRetry,
                )
            }
        }
    }
}

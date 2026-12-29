package io.github.madeye.meow.ui.screens.home

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.BaseService.State
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeCommand.Result
import io.github.madeye.meow.preference.WifiModeConfig
import io.github.madeye.meow.preference.WifiModeRule
import io.github.madeye.meow.preference.WifiModeState
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class HomeViewModelTest {
    private val rule = WifiModeRule("Cafe", "rule")
    private val shown = WifiModeState(
        config = WifiModeConfig(true, listOf(rule)), generation = 4, revision = 8,
        wifi = true, ssid = rule.ssid,
    )

    @Test fun noSnapshotPendingNetworkAndTransitionsCannotQueueASelection() = runTest {
        val loading = HomeUiState()
        val pending = loading.copy(wifiMode = shown.copy(generation = null, ssid = null))
        val connecting = HomeUiState(state = State.Connecting, wifiMode = shown)
        for (state in listOf(loading, pending, connecting, connecting.copy(state = State.Stopping))) {
            assertFalse(state.canSelectMode)
            assertEquals(Result.Failed, HomeViewModel.sendSelection(state, RouteMode.Direct) {
                error("Disabled selector sent a command")
            })
        }
    }

    @Test fun stoppedSelectionCarriesTheRenderedTargetAndPropagatesRejection() = runTest {
        val stopped = HomeUiState(state = State.Stopped, wifiMode = shown)
        val commands = mutableListOf<WifiModeCommand.Select>()
        val result = HomeViewModel.sendSelection(stopped, RouteMode.Direct) {
            commands.add(it)
            Result.Failed
        }
        assertEquals(Result.Failed, result)
        val command = commands.single()
        assertEquals(RouteMode.Direct, command.mode)
        assertEquals(4L, command.target.generation)
        assertEquals(rule, command.target.rule)
        assertTrue(command.target.enabled)
        assertEquals(8L, command.target.revision)
    }

    @Test fun offStillAllowsDefaultEditsWithoutAPhysicalNetwork() = runTest {
        val off = HomeUiState(wifiMode = WifiModeState())
        val result = HomeViewModel.sendSelection(off, RouteMode.Global) {
            assertFalse(it.target.enabled)
            assertNull(it.target.generation)
            assertNull(it.target.rule)
            Result.Applied
        }
        assertEquals(Result.Applied, result)
    }
}

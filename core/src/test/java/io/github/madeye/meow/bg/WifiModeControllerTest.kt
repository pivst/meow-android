package io.github.madeye.meow.bg

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.api.RouteMode.Direct
import io.github.madeye.meow.api.RouteMode.Global
import io.github.madeye.meow.api.RouteMode.Rule
import io.github.madeye.meow.preference.RouteModeStore
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeCommand.Action
import io.github.madeye.meow.preference.WifiModeCommand.Result
import io.github.madeye.meow.preference.WifiModeConfig
import io.github.madeye.meow.preference.WifiModeRule
import io.github.madeye.meow.preference.WifiModeState.Suggestion
import java.io.File
import java.io.IOException
import org.junit.Assert.*
import org.junit.Test
import org.junit.rules.TemporaryFolder

class WifiModeControllerTest {
    @get:org.junit.Rule val folder = TemporaryFolder()

    private var default: RouteMode? = Rule
    private var defaultWrites = 0
    private var failDefaultWrite = false
    private var saved = WifiModeConfig(true, listOf(WifiModeRule("Home", "direct", "wifi")))
    private val controller = WifiModeController(saved, { saved = it }) {
        if (failDefaultWrite) throw IOException("Cannot write the default")
        default = it
        defaultWrites++
    }
    private val state get() = controller.state(default ?: Rule)
    private fun execute(command: WifiModeCommand) = controller.execute(command, default, default ?: Rule)
    private fun send(action: Action) = execute(WifiModeCommand(action, visit = state.visit))
    private fun select(mode: RouteMode) =
        execute(WifiModeCommand(Action.Select, mode, visit = state.visit))
    private fun join(name: String?) = controller.network(WifiIdentity(true, name))

    @Test fun effectiveModeResolvesRememberedOverrideDefaultUnknownCellularAndDisabled() {
        assertEquals(Rule, state.mode)
        join("Home")
        assertEquals(Direct, state.mode)
        select(Global)
        assertEquals(Global, state.mode)
        assertEquals(0, defaultWrites)
        join(null)
        assertEquals(Rule, state.mode)
        join("Home")
        assertEquals(Direct, state.mode)
        controller.network(WifiIdentity())
        assertEquals(Rule, state.mode)
        execute(WifiModeCommand(Action.Enable, enabled = false))
        join("Home")
        assertEquals(Rule, state.mode)
        select(Global)
        assertEquals(1, defaultWrites)
        assertEquals(Direct, saved.find("Home")?.routeMode)
    }

    @Test fun overrideSurvivesCapabilityNoiseAndExpiresOnIdentityChangeOrVpnStop() {
        join("Home")
        select(Global)
        val visit = state.visit
        join("Home")
        assertEquals(visit, state.visit)
        assertEquals(Global, state.overrideMode)
        join("Office")
        assertNull(state.overrideMode)
        assertEquals(Result.Stale, execute(WifiModeCommand(Action.Remember, visit = visit)))
        join("Home")
        select(Global)
        controller.newVisit() // detach invalidates the current visit, including pending commands
        assertNull(state.overrideMode)
        assertEquals(Direct, state.mode)
    }

    @Test fun rememberingSuggestionRestoresPriorDefaultAndKeepsEffectiveMode() {
        join("Café")
        assertEquals(Result.Applied, select(Global))
        assertEquals(Global, default)
        assertEquals(Global, state.mode)
        assertEquals(Suggestion(Global, Rule), state.suggestion)

        assertEquals(Result.Applied, send(Action.RememberSuggestion))
        assertEquals(Rule, default)
        assertEquals(Global, saved.find("Café")?.routeMode)
        assertEquals(Global, state.mode)
        assertNull(state.suggestion)

        join("Office")
        assertEquals(Rule, state.mode)
    }

    @Test fun rememberingSuggestionLeavesAnUnsetDefaultFollowingTheProfile() {
        val file = File(folder.root, "route_mode")
        val store = RouteModeStore(file)
        val controller = WifiModeController(saved, { saved = it }, store::save)
        controller.network(WifiIdentity(true, "Office"))
        val visit = controller.state(Rule).visit
        fun send(command: WifiModeCommand): Result {
            val savedDefault = store.load()
            return controller.execute(command, savedDefault, savedDefault ?: Rule)
        }

        assertNull(store.load())
        assertEquals(Result.Applied, send(WifiModeCommand(Action.Select, Direct, visit = visit)))
        assertEquals(Direct, store.load())
        assertEquals(Result.Applied, send(WifiModeCommand(Action.RememberSuggestion, visit = visit)))
        assertEquals(Direct, saved.find("Office")?.routeMode)
        val savedOnRestart = RouteModeStore(file).load()
        assertNull(savedOnRestart)
        assertFalse(file.exists())
        controller.network(WifiIdentity())
        assertEquals(Global, controller.state(savedOnRestart ?: Global).mode)
    }

    @Test fun secondPickKeepsTheFirstPreviousDefault() {
        join("Café")
        select(Global)
        select(Direct)
        assertEquals(Direct, default)
        assertEquals(Suggestion(Direct, Rule), state.suggestion)
        assertEquals(Result.Applied, send(Action.RememberSuggestion))
        assertEquals(Rule, default)
        assertEquals(Direct, saved.find("Café")?.routeMode)
        assertEquals(Direct, state.mode)
    }

    @Test fun notNowKeepsThePickAsDefaultAndHidesSuggestionForTheVisit() {
        default = null
        join("Café")
        select(Global)
        assertEquals(Result.Applied, send(Action.Dismiss))
        assertEquals(Global, default)
        assertEquals(Global, state.mode)
        assertNull(state.suggestion)
        assertEquals(Result.Stale, send(Action.RememberSuggestion))

        select(Direct)
        assertEquals(Direct, default)
        assertNull(state.suggestion)
        assertNull(saved.find("Café"))
        join(null)
        join("Café")
        select(Global)
        assertEquals(Suggestion(Global, Direct), state.suggestion)
    }

    @Test fun staleSuggestionCommandAfterHandoverChangesNothing() {
        join("Café")
        select(Global)
        val remember = WifiModeCommand(Action.RememberSuggestion, visit = state.visit)
        join("Office")
        select(Direct)
        val before = state
        val beforeConfig = saved
        val beforeWrites = defaultWrites

        assertEquals(Result.Stale, execute(remember))
        assertEquals(before, state)
        assertEquals(beforeConfig, saved)
        assertEquals(beforeWrites, defaultWrites)
        assertEquals(Direct, default)
    }

    @Test fun connectedCardRememberKeepsTheCurrentDefault() {
        join("Café")
        select(Global)
        assertEquals(Result.Applied, send(Action.Remember))
        assertEquals(Global, saved.find("Café")?.routeMode)
        assertEquals(Global, default)
        assertEquals(1, defaultWrites)
        assertNull(state.suggestion)
    }

    @Test fun failedDefaultRestoreLeavesSuggestionRetryable() {
        default = null
        join("Café")
        select(Global)
        select(Rule)
        failDefaultWrite = true
        assertThrows(IOException::class.java) { send(Action.RememberSuggestion) }
        assertNull(saved.find("Café"))
        assertEquals(Rule, default)
        assertEquals(Suggestion(Rule, Rule, null), state.suggestion)

        failDefaultWrite = false
        assertEquals(Result.Applied, send(Action.RememberSuggestion))
        assertNull(default)
        assertEquals(Rule, state.mode)
    }

    @Test fun undoRestoresPriorOverrideAndRememberPreservesDnsAndDefault() {
        default = null
        join("Home")
        select(Global)
        val firstUndo = WifiModeCommand(Action.Undo, visit = state.visit, undoId = state.undoId)
        select(Rule)
        assertEquals(Result.Stale, execute(firstUndo))
        assertEquals(Result.Applied, execute(firstUndo.copy(undoId = state.undoId)))
        assertEquals(Global, state.overrideMode)
        assertEquals(Result.Applied, send(Action.Remember))
        assertEquals(Global, saved.find("Home")?.routeMode)
        assertEquals("wifi", saved.find("Home")?.dns)
        assertNull(state.overrideMode)
        assertNull(default)
        assertEquals(0, defaultWrites)
        execute(WifiModeCommand(Action.Forget, ssid = "Home"))
        assertEquals(Rule, state.mode)
        assertNull(saved.find("Home"))
    }

    @Test fun addByNameRejectsExactDuplicateAndKeepsSpaces() {
        val add = WifiModeCommand(Action.Add, Global, " Home ")
        assertEquals(Result.Applied, execute(add))
        assertEquals(Result.Duplicate, execute(add))
        assertEquals(Result.InvalidName, execute(add.copy(ssid = "网".repeat(11))))
        assertEquals(Global, saved.find(" Home ")?.routeMode)
        assertEquals(Direct, saved.find("Home")?.routeMode)
    }
}

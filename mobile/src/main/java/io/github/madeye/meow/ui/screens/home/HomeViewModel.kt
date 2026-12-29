package io.github.madeye.meow.ui.screens.home

import androidx.compose.runtime.Immutable
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import io.github.madeye.meow.analytics.Analytics
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.BaseService
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.repo.ProfileRepository
import io.github.madeye.meow.vpn.VpnStateRepository
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

@Immutable
data class HomeUiState(
    val state: BaseService.State = BaseService.State.Idle,
    val profileName: String = "",
    val hasProfile: Boolean = false,
    /** False until Room's first answer, so launch doesn't flash the no-profile prompt. */
    val profileLoaded: Boolean = false,
    val wifiMode: WifiModeState? = null,
) {
    val canSelectMode get() = !isBusy && wifiMode?.canSelect == true

    val isConnected: Boolean get() = state == BaseService.State.Connected

    /** Route-mode changes wait for transitions; an in-progress connect can be cancelled. */
    val isBusy: Boolean
        get() = state == BaseService.State.Connecting || state == BaseService.State.Stopping
}

class HomeViewModel(
    private val vpn: VpnStateRepository,
    private val profiles: ProfileRepository,
    private val analytics: Analytics,
    private val routeChanges: RouteChanges,
) : ViewModel() {

    private val modeSwitch = Mutex()

    val uiState: StateFlow<HomeUiState> = combine(
        vpn.state,
        profiles.observeSelected(),
        vpn.wifiModes,
    ) { state, profile, wifi ->
        HomeUiState(
            state = state,
            profileName = profile?.name.orEmpty(),
            hasProfile = profile != null,
            profileLoaded = true,
            wifiMode = wifi,
        )
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), HomeUiState())

    init {
        viewModelScope.launch {
            profiles.observeSelected().map { it?.yamlContent }.distinctUntilChanged().collect {
                withContext(Dispatchers.IO) {
                    vpn.wifiModeCommand(WifiModeCommand.Refresh)
                }
            }
        }
        viewModelScope.launch {
            vpn.wifiModes
                .map { state -> state?.mode?.takeIf { state.engineRunning && state.modeApplied } }
                .distinctUntilChanged()
                .collect { if (it != null && vpn.state.value == BaseService.State.Connected) routeChanges.notifyChanged() }
        }
    }

    fun onResume() {
        vpn.refresh()
    }

    fun onConnectRequested() = analytics.vpnConnect()

    fun onDisconnect(context: android.content.Context) {
        analytics.vpnDisconnect()
        vpn.requestStop(context)
    }

    suspend fun selectRouteMode(mode: RouteMode, shown: HomeUiState): WifiModeCommand.Result {
        val result = sendSelection(shown, mode) { command ->
            modeSwitch.withLock { withContext(Dispatchers.IO) { vpn.wifiModeCommand(command) } }
        }
        if (result == WifiModeCommand.Result.Applied) analytics.routeModeSelect(mode.wire)
        return result
    }

    internal companion object {
        suspend fun sendSelection(
            shown: HomeUiState,
            mode: RouteMode,
            send: suspend (WifiModeCommand.Select) -> WifiModeCommand.Result,
        ): WifiModeCommand.Result {
            // Never wait for a newer snapshot to supply a target for an earlier tap.
            if (!shown.canSelectMode) return WifiModeCommand.Result.Failed
            return send(requireNotNull(shown.wifiMode).select(mode))
        }
    }
}

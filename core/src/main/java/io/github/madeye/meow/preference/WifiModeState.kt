package io.github.madeye.meow.preference

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.WifiIdentity
import kotlinx.serialization.Serializable

@Serializable
data class WifiModeState(
    val config: WifiModeConfig = WifiModeConfig(),
    val wifi: Boolean = false,
    val ssid: String? = null,
    val access: WifiIdentity.Access = WifiIdentity.Access.Ready,
    val defaultMode: RouteMode = RouteMode.Rule,
    val mode: RouteMode = RouteMode.Rule,
    val visit: String = "",
    val overrideMode: RouteMode? = null,
    val undoId: Long = 0,
    val followsProfile: Boolean = true,
    val engineRunning: Boolean = false,
    val modeApplied: Boolean = true,
    val privateDnsProvider: String? = null,
) {
    fun dnsHandle(api: Int, handle: Long): Long =
        if (api >= 29 && config.enabled && wifi && mode == RouteMode.Direct && remembered?.usesWifiDns == true) handle else 0L

    fun privateDnsNote(api: Int): String? = privateDnsProvider?.takeIf { api >= 29 && it.isNotBlank() }

    /** A saved rule stays editable even if automatic switching is off. */
    val remembered: WifiModeRule? get() = config.find(ssid)
}

@Serializable
data class WifiModeCommand(
    val action: Action,
    val mode: RouteMode? = null,
    val ssid: String? = null,
    val visit: String? = null,
    val undoId: Long = 0,
    val enabled: Boolean = false,
    val dns: String? = null,
) {
    enum class Action { Refresh, Select, Undo, Remember, SetDefault, Enable, Add, Edit, Forget }
    enum class Result { Applied, Stale, InvalidName, Duplicate, Failed }
}

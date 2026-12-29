package io.github.madeye.meow.preference

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.WifiIdentity
import io.github.madeye.meow.core.R
import kotlinx.serialization.Serializable

@Serializable
data class WifiModeState(
    val config: WifiModeConfig = WifiModeConfig(),
    val wifi: Boolean = false,
    val ssid: String? = null,
    val access: WifiIdentity.Access = WifiIdentity.Access.Ready,
    val defaultMode: RouteMode = RouteMode.Rule,
    val mode: RouteMode = RouteMode.Rule,
    /** Null while disconnected or awaiting confirmation of a physical network. */
    val generation: Long? = null,
    val revision: Long = 0,
    val overrideMode: RouteMode? = null,
    val followsProfile: Boolean = true,
    val engineRunning: Boolean = false,
    val modeApplied: Boolean = true,
    val dns: Dns = Dns.Off,
    val privateDnsProvider: String? = null,
) {
    @Serializable enum class Dns { Off, Active, Waiting, Failed }

    internal fun dnsStatus(requested: Boolean, hasServers: Boolean) = when {
        !engineRunning || !requested -> Dns.Off
        !modeApplied -> Dns.Failed
        !hasServers -> Dns.Waiting
        else -> Dns.Active
    }

    // Only localized constants enter this string. It also appears on the lock screen.
    fun routingStatus(text: (Int) -> String): String {
        val applied = when (mode) {
            RouteMode.Rule -> R.string.routing_rule
            RouteMode.Global -> R.string.routing_global
            RouteMode.Direct -> R.string.routing_direct
        }
        val source = when {
            !modeApplied -> R.string.routing_engine
            !config.enabled && mode != defaultMode -> R.string.routing_dashboard
            overrideMode != null -> R.string.routing_temporary
            matched != null -> R.string.routing_saved
            followsProfile -> R.string.routing_profile
            else -> R.string.routing_default
        }
        val status = if (!engineRunning) R.string.routing_stopped else when (dns) {
            Dns.Active -> R.string.routing_dns_active
            Dns.Waiting -> R.string.routing_dns_waiting
            Dns.Failed -> R.string.routing_dns_failed
            Dns.Off -> R.string.routing_dns_off
        }
        return listOf(applied, source, status).joinToString(" · ", transform = text)
    }

    fun pinHandle(handle: Long): Long =
        if (wifi && generation != null && config.enabled && mode == RouteMode.Direct &&
            (overrideMode == RouteMode.Direct || matched?.routeMode == RouteMode.Direct)) handle else 0L

    fun dnsHandle(api: Int, handle: Long): Long =
        if (api >= 29 && mode == RouteMode.Direct && matched?.usesWifiDns == true) handle else 0L

    fun privateDnsNote(api: Int): String? = privateDnsProvider?.takeIf { api >= 29 && it.isNotBlank() }

    /** A saved rule stays editable even if automatic switching is off. */
    val remembered: WifiModeRule? get() = config.find(ssid)
    val canSelect get() = !config.enabled || generation != null
    val matched get() = if (config.enabled && wifi && generation != null) remembered else null
    val target get() = WifiModeTarget(generation, matched, config.enabled, revision, defaultMode)

    fun select(mode: RouteMode?) = WifiModeCommand.Select(mode, target)
    fun setAsDefault() = WifiModeCommand.SetDefault(mode, target)

    fun remember(dns: String? = null) = WifiModeCommand.SetRule(
        target, requireNotNull(ssid), mode, dns, create = remembered == null, rememberCurrent = true,
    )
}

/** The small part of the rendered snapshot needed to validate a tap. */
@Serializable
data class WifiModeTarget(
    val generation: Long?,
    val rule: WifiModeRule?,
    val enabled: Boolean,
    val revision: Long,
    val defaultMode: RouteMode,
)

@Serializable
sealed interface WifiModeCommand {
    val target: WifiModeTarget?

    @Serializable data object Refresh : WifiModeCommand {
        override val target: WifiModeTarget? get() = null
    }

    /** Null resets a temporary choice. */
    @Serializable data class Select(val mode: RouteMode?, override val target: WifiModeTarget) : WifiModeCommand
    @Serializable data class SetDefault(val mode: RouteMode, override val target: WifiModeTarget) : WifiModeCommand

    /** Change the switch when present, otherwise set the default (null follows the profile). */
    @Serializable data class Configure(
        override val target: WifiModeTarget,
        val defaultMode: RouteMode? = null,
        val enabled: Boolean? = null,
    ) : WifiModeCommand

    /** Null mode forgets a rule. Only Remember requires a matching connected network. */
    @Serializable data class SetRule(
        override val target: WifiModeTarget,
        val ssid: String,
        val mode: RouteMode?,
        val dns: String? = null,
        val create: Boolean = false,
        val rememberCurrent: Boolean = false,
    ) : WifiModeCommand

    enum class Result { Applied, InvalidName, Duplicate, Failed }
}

package io.github.madeye.meow.bg

import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeCommand.Result
import io.github.madeye.meow.preference.WifiModeConfig
import io.github.madeye.meow.preference.WifiModeRule
import io.github.madeye.meow.preference.WifiModeState

/** Called exclusively by the service's serialized queue. Temporary picks live only here. */
internal class WifiModeController(
    initialConfig: WifiModeConfig,
    private val saveConfig: (WifiModeConfig) -> Unit,
    private val api: Int,
    initialRevision: Long = 0,
    private val saveDefault: (RouteMode?) -> Unit,
) {
    @Volatile var config = initialConfig
        private set
    val enabled get() = WifiIdentity.supported(api) && config.enabled
    private var identity = WifiIdentity()
    private var override: RouteMode? = null
    private var generation: Long? = null
    private var revision = initialRevision

    fun network(next: WifiIdentity, physicalGeneration: Long?) {
        val confirmed = if (physicalGeneration == null) WifiIdentity() else next
        if (generation == physicalGeneration && identity == confirmed) return
        generation = physicalGeneration
        identity = confirmed
        // A -> pending -> A can reuse the same physical generation.
        override = null
        revision++
    }

    fun stop() {
        override = null
        revision++
    }

    fun state(defaultMode: RouteMode, access: WifiIdentity.Access = WifiIdentity.Access.Ready): WifiModeState {
        val snapshot = WifiModeState(
            config = if (enabled == config.enabled) config else config.copy(enabled = false),
            wifi = identity.isWifi, ssid = identity.name, access = access,
            defaultMode = defaultMode, generation = generation, revision = revision, overrideMode = override,
        )
        return snapshot.copy(mode = override ?: snapshot.matched?.routeMode ?: defaultMode)
    }

    fun execute(command: WifiModeCommand, defaultMode: RouteMode): Result {
        val current = state(defaultMode)
        if (command != WifiModeCommand.Refresh && command.target != current.target) return Result.Failed
        when (command) {
            WifiModeCommand.Refresh -> Unit
            is WifiModeCommand.Configure -> {
                if (command.enabled == null) {
                    writeDefault(command.defaultMode)
                } else if (command.enabled != config.enabled) {
                    update(config.copy(enabled = command.enabled))
                    override = null
                }
            }
            is WifiModeCommand.Select -> {
                if (!current.canSelect) return Result.Failed
                if (!enabled) {
                    writeDefault(command.mode ?: return Result.Failed)
                } else {
                    val baseline = current.matched?.routeMode ?: defaultMode
                    override = command.mode?.takeUnless { it == baseline }
                    revision++
                }
            }
            is WifiModeCommand.SetDefault -> {
                if (command.mode != override || identity.name != null) return Result.Failed
                writeDefault(command.mode)
            }
            is WifiModeCommand.SetRule -> return setRule(command, current)
        }
        return Result.Applied
    }

    private fun writeDefault(mode: RouteMode?) {
        saveDefault(mode)
        revision++
        if (override == mode && config.find(identity.name) == null) override = null
    }

    private fun setRule(command: WifiModeCommand.SetRule, current: WifiModeState): Result {
        val (_, ssid, mode, dns) = command
        if (!WifiModeRule.validName(ssid)) return Result.InvalidName
        val previous = config.find(ssid)
        if (command.rememberCurrent) {
            if (!enabled || !current.canSelect || !identity.isWifi ||
                identity.name != ssid || mode != current.mode) return Result.Failed
            if (dns != null && (api < 29 || mode != RouteMode.Direct)) return Result.Failed
        }
        // Recheck the editor's intent in the writer, even if two screens were open.
        if (command.create && previous != null) return Result.Duplicate
        if (!command.create && previous == null) return Result.Failed
        val rules = if (mode == null) {
            config.rules.filterNot { it.ssid == ssid }
        } else {
            if (dns != null && dns != "profile" && !(dns == "wifi" && mode == RouteMode.Direct)) return Result.Failed
            val next = WifiModeRule(ssid, mode.wire, dns ?: previous?.dns ?: "profile")
            if (previous == null) config.rules + next else config.rules.map { if (it.ssid == ssid) next else it }
        }
        if (rules != config.rules) {
            update(config.copy(rules = rules))
            if (identity.name == ssid) override = null
        }
        return Result.Applied
    }

    private fun update(next: WifiModeConfig) {
        saveConfig(next)
        config = next
        revision++
    }
}

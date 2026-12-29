package io.github.madeye.meow.bg

import android.app.AppOpsManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.location.LocationManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import androidx.core.content.ContextCompat
import io.github.madeye.meow.Core
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.core.MeowCore
import io.github.madeye.meow.preference.RouteModeStore
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.preference.WifiModeStore
import java.io.IOException
import java.net.Inet6Address
import java.net.InetAddress
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch

internal fun usableWifiDnsServer(address: InetAddress): Boolean {
    // Normalize IPv4-mapped IPv6 before comparing against the VPN's advertised DNS.
    val ip = InetAddress.getByAddress(address.address)
    return !ip.isAnyLocalAddress && !ip.isLoopbackAddress && !ip.isMulticastAddress
        && ip !in TUN_DNS_ROUTERS
}

/**
 * The bound service owns the physical observer and persistent writes. Network deliveries,
 * settings, Home choices, and engine attachment all go through the same FIFO lane.
 */
internal class WifiModesRuntime(
    private val context: Context,
    private val publish: (WifiModeState) -> Unit,
) {
    private val queue = Channel<() -> Unit>(Channel.UNLIMITED)
    private val refreshPending = AtomicBoolean()
    // The service is the sole writer. Only advance cached state after a successful write.
    private var savedDefault = RouteModeStore.default.load()
    private val controller = WifiModeController(
        WifiModeStore.default.load(), WifiModeStore.default::save, Build.VERSION.SDK_INT,
        initialRevision = android.os.SystemClock.elapsedRealtimeNanos(),
    ) {
        RouteModeStore.default.save(it)
        savedDefault = it
    }
    private var access = WifiIdentity.access(context)
    private var readingName = controller.enabled && access == WifiIdentity.Access.Ready
    private var session: Session? = null
    private var applied: RouteMode? = null
    private var physical: PhysicalNetworkSnapshot? = null
    private var latestIdentity = WifiIdentity()
    private var lastState: WifiModeState? = null
    // Cache the latest delivery even while detached. Engine startup seeds
    // from activeNetwork, which can be the VPN or lag behind this callback.
    private var systemDns: List<String>? = null
    private val monitor = DefaultNetwork(context, onDnsServers = { servers ->
        queue.trySend {
            systemDns = servers
            if (session != null) MeowCore.nativeSetSystemDns(servers.toTypedArray())
        }
    }, onSnapshot = { next ->
        queue.trySend {
            val changed = next.generation != (physical?.generation ?: 0L)
            physical = next
            latestIdentity = next.identity
            reconcile()
            if (changed) session?.onNetwork?.invoke(next.network, next.capabilities)
        }
    })
    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = refresh()
    }
    private val appOps = context.getSystemService(AppOpsManager::class.java)
    private val listener = AppOpsManager.OnOpChangedListener { _, packageName ->
        if (packageName == context.packageName) refresh()
    }

    init {
        CoroutineScope(Dispatchers.IO).launch {
            try {
                RouteModeStore.default.migrate()
                WifiModeStore.default.migrate()
            } catch (_: IOException) {
                // The previous snapshot remains readable if migration could not commit.
            }
            for (work in queue) work()
        }
        ContextCompat.registerReceiver(
            context, receiver, IntentFilter(LocationManager.MODE_CHANGED_ACTION),
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        try {
            appOps.startWatchingMode(AppOpsManager.OPSTR_FINE_LOCATION, context.packageName, listener)
            appOps.startWatchingMode(AppOpsManager.OPSTR_COARSE_LOCATION, context.packageName, listener)
        } catch (_: RuntimeException) {
            // Capability deliveries, user commands and the existing VPN traffic tick also recheck access.
        }
        monitor.start(readingName)
    }

    private data class Session(
        val id: Long,
        val profileMode: RouteMode,
        val onNetwork: (Network?, NetworkCapabilities?) -> Unit,
    )

    suspend fun attach(
        id: Long,
        profileMode: RouteMode,
        bootMode: RouteMode,
        networkChanged: (Network?, NetworkCapabilities?) -> Unit,
    ) {
        submit(Unit) {
            session = Session(id, profileMode, networkChanged)
            applied = bootMode
            systemDns?.let { MeowCore.nativeSetSystemDns(it.toTypedArray()) }
            reconcile()
            networkChanged(physical?.network, physical?.capabilities)
        }
    }

    suspend fun detach(id: Long) {
        submit(Unit) {
            // A cancelled start can stop before attach. Never detach a newer session.
            if (session != null && session?.id != id) return@submit
            if (session != null) MeowCore.nativeSetWifiMode(id, "", 0L, "")
            session = null
            applied = null
            controller.stop()
            reconcile()
        }
    }

    fun refresh() {
        if (refreshPending.compareAndSet(false, true)) queue.trySend {
            refreshPending.set(false)
            reconcile()
        }
    }

    fun sendSnapshot() {
        queue.trySend { publish(reconcile()) }
    }

    suspend fun command(command: WifiModeCommand): WifiModeCommand.Result =
        submit(WifiModeCommand.Result.Failed) {
            // Recheck access before a network-specific write. Apply the result only once.
            syncIdentity()
            val result = try {
                controller.execute(command, defaultMode())
            } catch (_: IOException) {
                WifiModeCommand.Result.Failed
            }
            val state = reconcile()
            if (!state.modeApplied && result == WifiModeCommand.Result.Applied) WifiModeCommand.Result.Failed
            else result
        }

    fun close() {
        context.unregisterReceiver(receiver)
        appOps.stopWatchingMode(listener)
        monitor.stop()
        queue.close()
    }

    private fun defaultMode(): RouteMode =
        savedDefault ?: session?.profileMode ?: Core.currentProfile?.yamlContent?.let(RouteMode::configured) ?: RouteMode.Rule

    private fun syncIdentity() {
        access = WifiIdentity.access(context)
        val allowed = controller.enabled && access == WifiIdentity.Access.Ready
        if (allowed != readingName) {
            readingName = allowed
            latestIdentity = latestIdentity.copy(name = null)
            monitor.refreshIdentity(allowed)
        }
        controller.network(
            if (allowed) latestIdentity else latestIdentity.copy(name = null),
            physical?.takeIf { it.network != null }?.generation,
        )
    }

    private fun reconcile(): WifiModeState {
        syncIdentity()
        val desired = controller.state(defaultMode(), access)
        val running = session
        val network = physical?.network
        val handle = desired.dnsHandle(Build.VERSION.SDK_INT, network?.networkHandle ?: 0L)
        val servers = if (handle == 0L) emptyList() else physical?.links
            ?.let { link ->
                link.dnsServers.mapNotNull { address ->
                    if (!usableWifiDnsServer(address)) return@mapNotNull null
                    val host = address.hostAddress?.substringBefore('%') ?: return@mapNotNull null
                    if (address is Inet6Address) {
                        val scope = address.scopeId.takeIf { it != 0 }
                            ?: if (address.isLinkLocalAddress) {
                                link.interfaceName?.let { name ->
                                    runCatching { java.net.NetworkInterface.getByName(name)?.index?.takeIf { it > 0 } }.getOrNull()
                                } ?: return@mapNotNull null
                            } else 0
                        if (scope == 0) "[${host}]:53" else "[${host}%${scope}]:53"
                    } else "$host:53"
                }
            }.orEmpty()
        // An empty list keeps profile DNS until LinkProperties supplies a server.
        val mode = if (desired.mode == applied) "" else desired.mode.wire
        val success = running == null ||
            MeowCore.nativeSetWifiMode(running.id, mode, handle, servers.joinToString(","))
        if (success && running != null) applied = desired.mode
        val provider = if (Build.VERSION.SDK_INT >= 29) {
            physical?.links?.privateDnsServerName
        } else null
        val state = desired.copy(
            privateDnsProvider = provider,
            mode = if (success) desired.mode else applied ?: desired.defaultMode,
            followsProfile = savedDefault == null,
            engineRunning = running != null,
            modeApplied = success,
        )
        if (lastState != state) {
            lastState = state
            publish(state)
        }
        return state
    }

    private suspend fun <T> submit(fallback: T, work: () -> T): T {
        val result = CompletableDeferred<T>()
        if (queue.trySend { result.complete(runCatching(work).getOrDefault(fallback)) }.isFailure) return fallback
        return result.await()
    }
}

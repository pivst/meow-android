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
import android.os.Handler
import android.os.HandlerThread
import androidx.core.content.ContextCompat
import io.github.madeye.meow.Core
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.core.MeowCore
import io.github.madeye.meow.preference.RouteModeStore
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.preference.WifiModeStore
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch

internal fun WifiModeCommand.revokesRule() =
    this is WifiModeCommand.Configure && enabled == false ||
        this is WifiModeCommand.SetRule && mode == null && target.rule?.ssid == ssid

/** The observer owns physical state and revocation. Only the FIFO writes preferences
 * or waits for a dashboard writer. A queued operation never adopts a newer stamp. */
internal class WifiModesRuntime(
    private val context: Context,
    private val publish: (WifiModeState) -> Unit,
) {
    private val queue = Channel<() -> Unit>(Channel.UNLIMITED)
    private val refreshPending = AtomicBoolean()
    // The service is the sole writer. Only advance cached state after a successful write.
    @Volatile private var savedDefault = RouteModeStore.default.load()
    // FIFO only. Attach and successful default edits publish once even when off.
    private var appliedSession: Long? = null
    private val controller = WifiModeController(
        WifiModeStore.default.load(), WifiModeStore.default::save, Build.VERSION.SDK_INT,
        initialRevision = android.os.SystemClock.elapsedRealtimeNanos(),
    ) {
        RouteModeStore.default.save(it)
        savedDefault = it
        appliedSession = null
    }
    private var access = WifiIdentity.access(context)
    private var readingName = controller.enabled && access == WifiIdentity.Access.Ready
    @Volatile private var session: Session? = null
    private var physical: PhysicalNetworkSnapshot? = null
    private var lastState: WifiModeState? = null
    private val thread = HandlerThread("PhysicalNetwork").apply { start() }
    private val observer = Handler(thread.looper)
    private val monitor = DefaultNetwork(context, observer, onSnapshot = { observe(it) })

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
        val observed: Long,
        val profileMode: RouteMode,
        val onNetwork: (Network?, NetworkCapabilities?) -> Unit,
    )

    private fun leave(moved: Boolean, stopping: Boolean = false) {
        val old = session ?: return
        val saved = savedDefault
        val base = saved ?: old.profileMode
        val automatic = controller.enabled
        val stamp = MeowCore.nativeLeaveWifi(old.id, if (automatic) base.wire else "", moved)
        session = old.copy(observed = stamp)
        // Withdraw stale status and actions too, even if the FIFO is stalled.
        lastState?.let {
            val baseState = WifiModeState(config = it.config, defaultMode = base,
                mode = if (automatic) base else engineMode(base),
                followsProfile = saved == null, engineRunning = !stopping, revision = it.revision)
            lastState = baseState
            publish(baseState)
        }
    }

    private fun deliverDns(moved: Boolean = false) {
        session?.let {
            MeowCore.nativeSetSystemDns(it.id, it.observed, physical?.dns.orEmpty().toTypedArray(), moved)
        }
    }

    suspend fun attach(
        id: Long,
        profileMode: RouteMode,
        networkChanged: (Network?, NetworkCapabilities?) -> Unit,
    ) = submit(Unit) { done ->
        session = Session(id, 0, profileMode, networkChanged)
        if (physical?.network != null) deliverDns(true)
        networkChanged(physical?.network, physical?.capabilities)
        observe(done = { done.complete(Unit) })
    }

    suspend fun detach(id: Long) = submit(Unit) { done ->
        if (session?.id == id || session == null) {
            leave(false, stopping = true)
            session = null
            queue.trySend { controller.stop() }
            observe()
        }
        // The pump join and fd close can proceed even if a repair is stalled.
        done.complete(Unit)
    }

    fun refresh() {
        // A coalesced refresh samples current access, even after a leave.
        if (refreshPending.compareAndSet(false, true)) observer.post {
            refreshPending.set(false)
            observe()
        }
    }

    fun sendSnapshot() {
        // A newly registered listener must get a snapshot even if a same-link
        // update supersedes this refresh without changing the rendered state.
        observer.post {
            observe()
            lastState?.let(publish)
        }
    }

    suspend fun command(command: WifiModeCommand): WifiModeCommand.Result {
        val expected = session
        return submit(WifiModeCommand.Result.Failed) { done ->
            if (session !== expected) done.complete(WifiModeCommand.Result.Failed)
            else observe(command = command, done = { done.complete(it) })
        }
    }

    private fun observe(
        next: PhysicalNetworkSnapshot? = physical,
        command: WifiModeCommand = WifiModeCommand.Refresh,
        done: (WifiModeCommand.Result) -> Unit = {},
    ) {
        val previous = physical
        val now = WifiIdentity.access(context)
        val lostAccess = access == WifiIdentity.Access.Ready && now != access
        // Never recover a cached SSID on a later grant. Wait for a fresh callback.
        val current = if (next?.identity?.name != null && now != WifiIdentity.Access.Ready)
            next.copy(identity = next.identity.copy(name = null)) else next
        val moved = previous?.network != null && previous.network != next?.network
        val revoked = moved || lostAccess ||
            previous?.network != null && previous.identity != current?.identity ||
            command.revokesRule() && command.target == lastState?.target
        if (revoked) leave(moved)
        physical = current
        access = now
        if (current?.network != null && (revoked || previous !== current)) {
            deliverDns(previous?.network != current.network)
        }
        val ticket = session
        if (previous?.network != next?.network) ticket?.onNetwork?.invoke(next?.network, next?.capabilities)
        val queued = queue.trySend {
            // Replay even superseded transitions to expire picks on A -> pending -> A.
            if (lostAccess && controller.enabled) controller.stop()
            val allowed = controller.enabled && now == WifiIdentity.Access.Ready
            val identity = current?.identity ?: WifiIdentity()
            controller.network(if (allowed) identity else identity.copy(name = null),
                next?.takeIf { it.network != null }?.generation)
            val result = if (session !== ticket || lostAccess) WifiModeCommand.Result.Failed else try {
                controller.execute(command, defaultMode(ticket))
            } catch (_: IOException) {
                WifiModeCommand.Result.Failed
            }
            val success = session === ticket && reconcile(ticket, current, now)
            done(if (result == WifiModeCommand.Result.Applied && !success) WifiModeCommand.Result.Failed else result)
            val read = controller.enabled
            observer.post {
                if (session !== ticket) return@post
                val names = read && access == WifiIdentity.Access.Ready
                if (readingName != names) {
                    readingName = names
                    monitor.refreshIdentity(names)
                }
            }
        }
        if (queued.isFailure) done(WifiModeCommand.Result.Failed)
    }

    fun close() {
        context.unregisterReceiver(receiver)
        appOps.stopWatchingMode(listener)
        observer.post {
            monitor.stop()
            queue.close()
            thread.quitSafely()
        }
    }

    private fun defaultMode(running: Session?): RouteMode =
        savedDefault ?: running?.profileMode ?: Core.currentProfile?.yamlContent?.let(RouteMode::configured) ?: RouteMode.Rule

    private fun engineMode(fallback: RouteMode) = MeowCore.nativeEngineMode()?.let(RouteMode::fromWire) ?: fallback

    private fun reconcile(
        running: Session?, physical: PhysicalNetworkSnapshot?, access: WifiIdentity.Access,
    ): Boolean {
        val desired = controller.state(defaultMode(running), access)
        val network = physical?.network?.networkHandle ?: 0L
        val handle = desired.dnsHandle(Build.VERSION.SDK_INT, network)
        val publishMode = desired.config.enabled || appliedSession != running?.id
        val success = running == null || MeowCore.nativeSetWifiMode(
            running.id, running.observed, if (publishMode) desired.mode.wire else "", desired.pinHandle(network), handle,
        )
        // A pass under automation always leaves one explicit publish owed to Off.
        if (success) appliedSession = running?.id.takeIf { !desired.config.enabled }
        if (session !== running) return false
        val provider = if (Build.VERSION.SDK_INT >= 29) {
            physical?.links?.privateDnsServerName
        } else null
        val applied = desired.copy(
            privateDnsProvider = provider,
            mode = if (running == null || success && publishMode) desired.mode else engineMode(desired.defaultMode),
            followsProfile = savedDefault == null,
            engineRunning = running != null,
            modeApplied = success,
        )
        val state = applied.copy(dns = applied.dnsStatus(handle != 0L, !physical?.dns.isNullOrEmpty()))
        observer.post {
            if (session === running && this.physical === physical && lastState != state) {
                lastState = state
                publish(state)
            }
        }
        return success
    }

    private suspend fun <T> submit(fallback: T, work: (CompletableDeferred<T>) -> Unit): T {
        val result = CompletableDeferred<T>()
        if (!observer.post { work(result) }) return fallback
        return result.await()
    }
}

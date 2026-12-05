package io.github.madeye.meow.bg

import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

internal class StopDeadline(
    timeoutMillis: Long,
    scheduler: ScheduledExecutorService = executor,
    terminate: () -> Unit,
) {
    // Also arbitrates a timer that has already left the scheduler's queue.
    private val pending = AtomicBoolean(true)
    private val timer = scheduler.schedule({
        if (pending.compareAndSet(true, false)) terminate()
    }, timeoutMillis, TimeUnit.MILLISECONDS)

    fun finish(): Boolean {
        if (!pending.compareAndSet(true, false)) return false
        timer.cancel(false)
        return true
    }

    private companion object {
        val executor = ScheduledThreadPoolExecutor(1) { command ->
            Thread(command, "vpn-stop-deadline").apply { isDaemon = true }
        }.apply { removeOnCancelPolicy = true }
    }
}

// All service instances in :vpn share the same stop fence.
internal class StopGate {
    // After a replacement starts, an old service's Binder callback cannot arm a stop.
    private var owner: Any? = null
    @Volatile private var pending: StopDeadline? = null
    val armed: Boolean get() = pending != null

    @Synchronized
    fun claim(owner: Any): Boolean {
        if (armed) return false
        this.owner = owner
        return true
    }

    @Synchronized
    fun arm(owner: Any, deadline: () -> StopDeadline): StopDeadline? {
        if (armed || (this.owner != null && this.owner !== owner)) return null
        this.owner = owner
        return deadline().also { pending = it }
    }

    @Synchronized
    fun finish(deadline: StopDeadline): Boolean {
        // Expiry retains ownership even while the termination call is in progress.
        if (pending !== deadline || !deadline.finish()) return false
        pending = null
        owner = null
        return true
    }
}

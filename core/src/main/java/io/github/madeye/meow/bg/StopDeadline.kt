package io.github.madeye.meow.bg

import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

// Independent of Main and of the connecting coroutine. The winner owns the
// terminal decision, including when cancellation races an already dequeued timer.
internal class StopDeadline(timeoutMillis: Long, terminate: () -> Unit) {
    // Mutated under the owner lock. Read by Main only after finish wins.
    var restart = false
    private val pending = AtomicBoolean(true)
    private val timer = executor.schedule({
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

// One native engine and one watchdog authority per :vpn process. A deadline
// which has won keeps its owner until process exit, even before kill returns.
internal class StopOwners {
    var current: StopGate? = null
}

internal class StopGate(private val owners: StopOwners = processOwners) {
    private companion object {
        val processOwners = StopOwners()
    }
    @Volatile private var pending: StopDeadline? = null
    @Volatile var retired = false
        private set
    val armed: Boolean get() = pending != null

    fun claim(): Boolean = synchronized(owners) {
        if (retired || pending != null || owners.current != null) return false
        owners.current = this
        true
    }

    // Destroy prevents subsequent starts and late Binder arms. The current
    // owner must still finish teardown, or let its independent deadline win.
    fun retire(): Boolean = synchronized(owners) {
        retired = true
        owners.current === this
    }

    fun arm(
        timeoutMillis: Long,
        restart: Boolean = false,
        tunExit: Boolean = false,
        terminate: () -> Unit,
    ): StopDeadline? = synchronized(owners) {
        if (owners.current !== this) return null
        // A late worker exit must not cancel a pending reload, even if Main
        // still says Connected or the watchdog has already won.
        if (tunExit && (retired || pending != null)) return null
        // A stop or Binder revoke vetoes a reload even while Main is
        // waiting for the join. No later reload may undo that decision.
        pending?.let {
            if (!restart) it.restart = false
            return null
        }
        StopDeadline(timeoutMillis, terminate).also {
            it.restart = restart
            pending = it
        }
    }

    fun finish(deadline: StopDeadline): Boolean = synchronized(owners) {
        if (owners.current !== this || pending !== deadline || !deadline.finish()) return false
        if (retired) deadline.restart = false
        pending = null
        owners.current = null
        true
    }
}

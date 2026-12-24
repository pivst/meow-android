package io.github.madeye.meow.bg

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class TunExitTest {
    @Test fun queuedExitCannotVetoReloadOrOverrideExpiry() = runTest {
        for (expire in listOf(false, true)) {
            val owners = StopOwners()
            val gate = StopGate(owners)
            assertTrue(gate.claim())
            var stops = 0
            // Binder can arm before Main has left Connected.
            val exit = TunExit(this, { true }) {
                if (gate.arm(30_000, tunExit = true) {} != null) stops++
            }
            exit.report(exit.start())
            val expired = CountDownLatch(1)
            val deadline = gate.arm(if (expire) 0 else 30_000, restart = true) {
                expired.countDown()
            }!!
            if (expire) assertTrue(expired.await(3, TimeUnit.SECONDS))
            testScheduler.runCurrent()
            assertEquals(0, stops)
            assertTrue(deadline.restart)
            assertEquals(!expire, gate.finish(deadline))
            assertEquals(!expire, StopGate(owners).claim())
        }
    }

    @Test fun eofStopsTheConnectedSessionOnce() = runTest {
        var stops = 0
        val exit = TunExit(this, { true }) { stops++ }
        val id = exit.start()
        exit.report(id)
        exit.report(id)
        testScheduler.runCurrent()
        assertEquals(1, stops)
    }

    @Test fun requestedStopAndQueuedExitFromOldSessionAreSilent() = runTest {
        var connected = true
        var stops = 0
        val exit = TunExit(this, { connected }) { stops++ }
        val old = exit.start()
        exit.report(old)
        connected = false
        testScheduler.runCurrent()
        assertEquals(0, stops)
        exit.report(old)
        val current = exit.start()
        connected = true
        testScheduler.runCurrent()
        assertEquals(0, stops)
        exit.report(current)
        testScheduler.runCurrent()
        assertEquals(1, stops)
    }

    @Test fun workerReturnsWhileMainIsJoiningIt() = runTest {
        var connected = true
        var stops = 0
        val exit = TunExit(this, { connected }) { stops++ }
        val id = exit.start()
        val returned = CountDownLatch(1)
        thread(isDaemon = true) {
            exit.report(id)
            returned.countDown()
        }
        assertTrue(returned.await(3, TimeUnit.SECONDS))
        assertEquals(0, stops)
        connected = false
        testScheduler.runCurrent()
        assertEquals(0, stops)
    }
}

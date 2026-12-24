package io.github.madeye.meow.bg

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.*
import org.junit.Assert.*
import org.junit.Test

class StopDeadlineTest {
    @Test fun stalledJoinCannotPublishStoppedAfterDeadline() = runBlocking {
        val release = CompletableDeferred<Unit>()
        val connecting = launch(start = CoroutineStart.UNDISPATCHED) {
            withContext(NonCancellable) { release.await() }
        }
        val termination = CountDownLatch(1)
        val gate = StopGate(StopOwners())
        assertTrue(gate.claim())
        val deadline = gate.arm(20) { termination.countDown() }!!
        assertNull(gate.arm(60_000) { fail("duplicate stop") })
        val stop = async(start = CoroutineStart.UNDISPATCHED) {
            connecting.cancelAndJoin()
            gate.finish(deadline)
        }
        try {
            assertTrue(termination.await(3, TimeUnit.SECONDS))
            assertFalse(stop.isCompleted)
        } finally { release.complete(Unit) }
        assertFalse(stop.await())
        assertTrue(gate.armed)
    }

    @Test fun completedTeardownDisarmsOnlyItsOwnTimer() {
        val obsolete = CountDownLatch(1)
        val finished = StopDeadline(100) { obsolete.countDown() }
        assertTrue(finished.finish())
        val current = CountDownLatch(1)
        StopDeadline(150) { current.countDown() }
        assertTrue(current.await(3, TimeUnit.SECONDS))
        assertEquals(1L, obsolete.count)
        assertFalse(finished.finish())
    }

    @Test fun retiringInstanceExclusiveUntilJoinedAndCannotRearm() {
        val owners = StopOwners()
        val old = StopGate(owners)
        val replacement = StopGate(owners)
        assertTrue(old.claim())
        assertTrue(old.retire())
        val beforeJoin = old.arm(60_000) { fail("obsolete timer") }!!
        assertFalse(replacement.claim())
        assertNull(replacement.arm(60_000) { fail("competing timer") })
        assertTrue(old.finish(beforeJoin))
        assertTrue(replacement.claim())
        assertFalse(old.claim())
        assertNull(old.arm(1) { fail("retired binder callback") })
        val next = replacement.arm(60_000) { fail("new deadline") }!!
        assertFalse(old.finish(next))
        assertTrue(replacement.finish(next))
    }

    @Test fun expiryKeepsProcessFencedEvenBeforeTerminationReturns() {
        val owners = StopOwners()
        val old = StopGate(owners)
        val next = StopGate(owners)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        assertTrue(old.claim())
        val deadline = old.arm(20) { entered.countDown(); release.await() }!!
        try {
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertTrue(old.retire())
            assertFalse(old.finish(deadline))
            assertFalse(next.claim())
            assertNull(next.arm(1000) { fail("late takeover") })
        } finally { release.countDown() }
    }
}

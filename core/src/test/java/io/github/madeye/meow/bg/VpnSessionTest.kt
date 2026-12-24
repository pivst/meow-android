package io.github.madeye.meow.bg

import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.*
import org.junit.Assert.*
import org.junit.Test

class VpnSessionTest {
    @Test fun revokeDuringBlockedReloadVetoesRestart() = blockedReload(expire = false)
    @Test fun expiryDuringBlockedReloadKeepsOwnership() = blockedReload(expire = true)

    private fun blockedReload(expire: Boolean) {
        Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { main ->
            runBlocking {
                val owners = StopOwners()
                val old = StopGate(owners)
                val next = StopGate(owners)
                val entered = CountDownLatch(1)
                val release = CountDownLatch(1)
                val expired = CountDownLatch(1)
                val events = mutableListOf<String>()
                assertTrue(old.claim())
                val deadline = old.arm(if (expire) 50 else 60_000, restart = true) { expired.countDown() }!!
                val stopping = launch(main) {
                    stopAndCloseTun(detach = { events += "detach" }, stop = {
                        entered.countDown()
                        check(release.await(10, TimeUnit.SECONDS))
                        events += "join"
                    }, close = {
                        assertFalse(next.claim())
                        events += "close"
                    }, clear = {
                        assertFalse(next.claim())
                        events += "clear"
                    })
                    if (old.finish(deadline)) {
                        events += "stopped"
                        if (deadline.restart) events += "restart"
                    }
                }
                try {
                    assertTrue(entered.await(5, TimeUnit.SECONDS))
                    if (expire) assertTrue(expired.await(3, TimeUnit.SECONDS))
                    else assertNull(old.arm(60_000) { fail("second stop") })
                    val answered = CountDownLatch(1)
                    launch(main) {
                        assertFalse(next.claim())
                        answered.countDown()
                    }
                    assertTrue("Main blocked in stop", answered.await(3, TimeUnit.SECONDS))
                    assertEquals(listOf("detach"), events)
                    stopping.cancel()
                } finally {
                    release.countDown()
                }
                stopping.join()
                val cleanup = listOf("detach", "join", "close", "clear")
                assertEquals(if (expire) cleanup else cleanup + "stopped", events)
                assertEquals(!expire, next.claim())
            }
        }
    }

    @Test fun onlyLiveReloadMayRestart() {
        val gate = StopGate(StopOwners())
        assertNull(gate.arm(60_000) { fail("unowned") })
        for (action in listOf("reload", "close", "destroy")) {
            assertTrue(gate.claim())
            val deadline = gate.arm(60_000, restart = true) { fail("timeout") }!!
            if (action == "close") assertNull(gate.arm(60_000) { fail("duplicate") })
            if (action == "destroy") assertTrue(gate.retire())
            assertNull(gate.arm(60_000, restart = true) { fail("duplicate reload") })
            assertTrue(gate.finish(deadline))
            assertEquals(action == "reload", deadline.restart)
        }
        assertFalse(gate.claim())
    }

    @Test fun cancelledCallerAndFailedStopStillCleanUp() = runBlocking {
        val events = mutableListOf<String>()
        launch {
            cancel()
            try {
                stopAndCloseTun({ yield(); events += "detach" }, {
                    events += "stop"
                    throw IOException("stop failed")
                }, { events += "close" }, { events += "clear" })
            } catch (_: IOException) {
            }
        }.join()
        assertEquals(listOf("detach", "stop", "close", "clear"), events)
    }
}

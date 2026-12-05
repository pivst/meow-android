package io.github.madeye.meow.bg

import android.app.Application
import android.content.Intent
import android.net.VpnService as AndroidVpnService
import android.os.Looper
import android.os.PowerManager
import io.github.madeye.meow.Core
import io.github.madeye.meow.database.ClashProfile
import io.github.madeye.meow.database.PrivateDatabase
import kotlinx.coroutines.CoroutineScope
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ServiceController
import org.robolectric.annotation.Config
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class StopDeadlineServiceTest {
    private val services = mutableListOf<ServiceController<ProbeVpnService>>()

    @After fun destroyServices() {
        services.reversed().forEach { it.destroy() }
    }

    @Test fun blockedNativeTeardownTerminatesExactlyOnce() {
        repeat(12) {
            val gate = StopGate()
            val enteredNative = CountDownLatch(1)
            val releaseNative = CountDownLatch(1)
            val terminated = CountDownLatch(1)
            val calls = AtomicInteger()
            val vpn = service(gate) {
                StopDeadline(50) {
                    calls.incrementAndGet()
                    terminated.countDown()
                }
            }
            vpn.data.state = BaseService.State.Connected
            vpn.teardown = {
                enteredNative.countDown()
                releaseNative.awaitSignal()
            }
            val observe = background {
                try {
                    enteredNative.awaitSignal()
                    vpn.onRevoke()
                    terminated.awaitSignal()
                    assertEquals(BaseService.State.Stopping, vpn.data.state)
                } finally {
                    releaseNative.countDown()
                }
            }
            // The fake native join runs synchronously on the service's Main.
            vpn.onRevoke()
            observe.get(5, TimeUnit.SECONDS)
            vpn.onRevoke()
            assertEquals(BaseService.State.Stopping, vpn.data.state)
            assertEquals(1, calls.get())
            assertTrue(gate.armed)
        }
    }

    @Test fun binderRevokeExpiresBeforeMainDispatchAndFencesReplacement() {
        repeat(12) {
            val gate = StopGate()
            val enteredTermination = CountDownLatch(1)
            val releaseTermination = CountDownLatch(1)
            val calls = AtomicInteger()
            val vpn = service(gate) {
                StopDeadline(50) {
                    calls.incrementAndGet()
                    enteredTermination.countDown()
                    releaseTermination.awaitSignal()
                }
            }
            val replacement = service(gate) { error("Replacement cannot arm a deadline") }
            vpn.data.state = BaseService.State.Connected
            try {
                background { vpn.onRevoke() }.get(5, TimeUnit.SECONDS)
                enteredTermination.awaitSignal()
                assertEquals(BaseService.State.Connected, vpn.data.state)

                replacement.start()
                assertEquals(BaseService.State.Stopped, replacement.data.state)
                shadowOf(Looper.getMainLooper()).idle()
                assertEquals(BaseService.State.Stopping, vpn.data.state)
                replacement.start()
                assertEquals(0, replacement.starts)
                assertEquals(1, calls.get())
            } finally {
                releaseTermination.countDown()
            }
        }
    }

    @Test fun completedStopCancelsDequeuedTimerAndAllowsNewSession() {
        Core.init(RuntimeEnvironment.getApplication())
        PrivateDatabase.profileDao.insert(ClashProfile(name = "VPN test", selected = true))
        repeat(12) {
            HeldTimer().use { timer ->
                val gate = StopGate()
                val calls = AtomicInteger()
                var arms = 0
                val vpn = service(gate) {
                    arms++
                    StopDeadline(50, timer) { calls.incrementAndGet() }
                }
                vpn.data.state = BaseService.State.Connected
                vpn.teardown = { timer.dequeued.awaitSignal() }

                vpn.onRevoke()
                assertEquals(BaseService.State.Stopped, vpn.data.state)
                assertTrue(timer.future.isCancelled)

                val replacement = service(gate) { error("Unexpected stop of new session") }
                replacement.start()
                assertEquals(1, replacement.starts)
                assertEquals(BaseService.State.Connected, replacement.data.state)
                vpn.onRevoke()
                assertEquals(1, arms)

                timer.release.countDown()
                timer.ran.awaitSignal()
                assertEquals(0, calls.get())
                assertEquals(BaseService.State.Connected, replacement.data.state)
            }
        }
    }

    private fun service(gate: StopGate, deadline: () -> StopDeadline): ProbeVpnService {
        val controller = Robolectric.buildService(ProbeVpnService::class.java).create()
        services += controller
        return controller.get().apply {
            data = BaseService.Data(this, gate, deadline)
            // Starting the real notification must not start a JNI traffic ticker.
            shadowOf(getSystemService(PowerManager::class.java)).turnScreenOn(false)
        }
    }

    private fun background(block: () -> Unit): FutureTask<Unit> =
        FutureTask(block).also { Thread(it, "test-binder").start() }

    class ProbeVpnService : AndroidVpnService(), BaseService.Interface {
        override lateinit var data: BaseService.Data
        override val tag = "StopDeadlineServiceTest"
        var teardown: () -> Unit = {}
        var starts = 0
            private set

        fun start() = onStartCommand(Intent(this, javaClass), 0, 1)

        override fun onStartCommand(intent: Intent?, flags: Int, startId: Int) =
            super<BaseService.Interface>.onStartCommand(intent, flags, startId)

        override fun onBind(intent: Intent) = super<AndroidVpnService>.onBind(intent)
        override fun onRevoke() = stopRunner()
        override fun createNotification() = ServiceNotification(this, "test-vpn")
        override suspend fun startProcesses() { starts++ }
        override fun killProcesses(scope: CoroutineScope) = teardown()

        override fun onDestroy() {
            if (data.closeReceiverRegistered) unregisterReceiver(data.closeReceiver)
            data.notification?.destroy()
            data.binder.close()
            super.onDestroy()
        }
    }
}

class StopDeadlineRaceTest {
    @Test fun completionAndExpiryHaveOneWinner() {
        var expiryWins = 0
        repeat(100) {
            HeldTimer().use { timer ->
                val gate = StopGate()
                val owner = Any()
                val calls = AtomicInteger()
                val deadline = checkNotNull(gate.arm(owner) {
                    StopDeadline(0, timer) { calls.incrementAndGet() }
                })
                timer.dequeued.awaitSignal()

                timer.release.countDown()
                val finished = gate.finish(deadline)
                timer.ran.awaitSignal()
                assertEquals(if (finished) 0 else 1, calls.get())
                assertEquals(!finished, gate.armed)
                if (!finished) expiryWins++
            }
        }
        println("100 races: ${100 - expiryWins} completion wins, $expiryWins expiry wins")
    }
}

// Hold a dequeued timer so cancellation cannot prevent entry to its callback.
private class HeldTimer : ScheduledThreadPoolExecutor(1), AutoCloseable {
    val dequeued = CountDownLatch(1)
    val release = CountDownLatch(1)
    val ran = CountDownLatch(1)
    lateinit var future: ScheduledFuture<*>
        private set

    override fun schedule(command: Runnable, delay: Long, unit: TimeUnit): ScheduledFuture<*> =
        super.schedule({
            dequeued.countDown()
            release.awaitSignal()
            command.run()
            ran.countDown()
        }, delay, unit).also { future = it }

    override fun close() {
        release.countDown()
        shutdownNow()
    }
}

private fun CountDownLatch.awaitSignal() {
    assertTrue("Timed out waiting for the test thread", await(5, TimeUnit.SECONDS))
}

package io.github.madeye.meow.bg

import android.app.Application
import android.content.IntentFilter
import android.os.Looper
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import androidx.core.content.ContextCompat
import kotlinx.coroutines.Job
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], manifest = Config.NONE)
class VpnDestroyTest {
    @Test fun destroyCancelsAnInProgressStart() {
        var live = 0
        repeat(12) {
            val controller = Robolectric.buildService(VpnService::class.java).create()
            val vpn = controller.get()
            val start = Job()
            vpn.data.connectingJob = start
            vpn.data.state = BaseService.State.Connecting
            controller.destroy()
            if (!start.isCancelled) live++
            start.cancel()
        }
        assertEquals("start jobs still live after onDestroy", 0, live)
    }

    @Test fun destroyUnregistersTheCloseReceiver() {
        var registered = 0
        repeat(12) {
            val controller = Robolectric.buildService(VpnService::class.java).create()
            val vpn = controller.get()
            val app = vpn.application
            val receiver = vpn.data.newCloseReceiver()
            ContextCompat.registerReceiver(vpn, receiver, IntentFilter("test.CLOSE"), ContextCompat.RECEIVER_NOT_EXPORTED)
            vpn.data.closeReceiver = receiver
            controller.destroy()
            if (shadowOf(app).registeredReceivers.any { it.broadcastReceiver === receiver }) {
                registered++
                vpn.unregisterReceiver(receiver)
            }
        }
        assertEquals("receivers still registered after onDestroy", 0, registered)
    }

    @Test fun retiredOwnerKeepsEngineUntilItsConnectingJobJoins() {
        val oldController = Robolectric.buildService(VpnService::class.java).create()
        val newController = Robolectric.buildService(VpnService::class.java).create()
        val old = oldController.get()
        val replacement = newController.get()
        assertTrue(old.data.claimEngine())
        old.data.state = BaseService.State.Connecting
        val release = CompletableDeferred<Unit>()
        val start = Job()
        old.data.connectingJob = start
        CoroutineScope(start + Dispatchers.Main.immediate).launch(start = CoroutineStart.UNDISPATCHED) {
            withContext(NonCancellable) { release.await() }
        }

        oldController.destroy()
        try {
            assertTrue(start.isCancelled)
            assertFalse(start.isCompleted)
            assertFalse(replacement.data.claimEngine())
        } finally {
            release.complete(Unit)
            shadowOf(Looper.getMainLooper()).idle()
        }

        assertTrue(start.isCompleted)
        assertFalse(old.data.claimEngine())
        assertTrue(replacement.data.claimEngine())
        newController.destroy()
        shadowOf(Looper.getMainLooper()).idle()
    }
}

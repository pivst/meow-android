package io.github.madeye.meow.bg

import kotlin.coroutines.Continuation
import kotlin.coroutines.resume
import kotlin.coroutines.suspendCoroutine
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

class ConnectionStartTest {
    @Test fun cancelledNativeStartCannotPublishConnected() = runTest {
        var connectedCount = 0
        repeat(12) {
            lateinit var nativeReturn: Continuation<Unit>
            val connecting = launch(start = CoroutineStart.UNDISPATCHED) {
                runConnectionStart({}, { suspendCoroutine { nativeReturn = it } }) {
                    connectedCount++
                }
            }

            connecting.cancel()
            nativeReturn.resume(Unit)
            connecting.join()
        }
        assertEquals("Connected publications across 12 cancelled starts", 0, connectedCount)
    }

    @Test fun cancelledPreInitCannotEnterNativeStartup() = runTest {
        var startCount = 0
        repeat(12) {
            lateinit var initialized: Continuation<Unit>
            val connecting = launch(start = CoroutineStart.UNDISPATCHED) {
                runConnectionStart({ suspendCoroutine { initialized = it } }, { startCount++ }) {}
            }

            connecting.cancel()
            initialized.resume(Unit)
            connecting.join()
        }
        assertEquals("Native starts across 12 cancelled initializations", 0, startCount)
    }

    @Test fun successfulStartPublishesOnceAfterNativeStartup() = runTest {
        val events = mutableListOf<String>()
        runConnectionStart({ events.add("initialize") }, { events.add("start") }) {
            events.add("connected")
        }
        assertEquals(listOf("initialize", "start", "connected"), events)
    }
}

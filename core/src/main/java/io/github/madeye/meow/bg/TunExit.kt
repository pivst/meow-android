package io.github.madeye.meow.bg

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.launch

internal class TunExit(
    private val main: CoroutineScope,
    private val connected: () -> Boolean,
    private val stop: () -> Unit,
) {
    private var session = 0L

    fun start(): Long = ++session

    // Called on a native worker. Never wait for Main: it may be joining
    // this very worker. Read the session only on Main, after dispatch.
    fun report(id: Long) {
        main.launch {
            if (id == session && connected()) {
                session++
                stop()
            }
        }
    }
}

package io.github.madeye.meow.ui.screens.proxies

import androidx.lifecycle.viewModelScope
import io.github.madeye.meow.api.MeowApi
import io.github.madeye.meow.bg.BaseService
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.setMain
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class ProxyGroupsViewModelTest {
    private val main = Executors.newSingleThreadExecutor().asCoroutineDispatcher()
    private val server = MockWebServer()
    private val vpn = MutableStateFlow(BaseService.State.Connected)
    private val selected = MutableStateFlow<Long?>(1)
    private val running = MutableStateFlow<Long?>(1)
    private val saves = CopyOnWriteArrayList<Pair<Long, String>>()
    private val writes = CopyOnWriteArrayList<Pair<String, String>>()
    private val picks = ConcurrentHashMap(mapOf("G" to "A", "H" to "A"))
    private val reads = AtomicInteger()
    @Volatile private var failRead = false
    @Volatile private var failWrite = false
    @Volatile private var writeGate: CountDownLatch? = null
    @Volatile private var readGate: CountDownLatch? = null
    @Volatile private var readArrived = CountDownLatch(1)
    @Volatile private var writeArrived = CountDownLatch(1)
    private lateinit var vm: ProxyGroupsViewModel

    @Before fun start() {
        Dispatchers.setMain(main)
        server.dispatcher = object : Dispatcher() {
            override fun dispatch(request: RecordedRequest): MockResponse {
                val path = request.requestUrl!!.encodedPath
                if (request.method == "PUT") {
                    val group = path.substringAfterLast('/')
                    val node = if (request.body.readUtf8().contains("\"B\"")) "B" else "A"
                    writes += group to node
                    if (group == "G" && node == "B") {
                        writeArrived.countDown()
                        check(writeGate?.await(4, TimeUnit.SECONDS) != false)
                    }
                    if (failWrite) return MockResponse().setResponseCode(503)
                    picks[group] = node
                    return MockResponse().setResponseCode(204)
                }
                return when (path) {
                    "/configs" -> MockResponse().setBody("""{"mode":"rule"}""")
                    "/api/proxy-groups" -> MockResponse().setBody("[]")
                    "/proxies" -> {
                        val groups = picks.toMap()
                        reads.incrementAndGet()
                        readArrived.countDown()
                        check(readGate?.await(4, TimeUnit.SECONDS) != false)
                        if (failRead) MockResponse().setResponseCode(503) else MockResponse().setBody(
                            """{"proxies":{
                                "G":{"type":"Selector","now":"${groups["G"]}","all":["A","B"]},
                                "H":{"type":"Selector","now":"${groups["H"]}","all":["A","B"]},
                                "A":{"type":"Direct"},"B":{"type":"Direct"}
                            }}""",
                        )
                    }
                    else -> MockResponse().setResponseCode(404)
                }
            }
        }
        server.start()
        runBlocking(main) {
            vm = ProxyGroupsViewModel(
                vpn, selected, running, {}, { selected.value }, { id, node -> saves += id to node },
                {}, MeowApi(server.url("/")), { emptyMap() },
            )
            vm.viewModelScope.launch { vm.uiState.collect {} }
        }
    }

    @After fun stop() {
        writeGate?.countDown()
        readGate?.countDown()
        runBlocking { vm.viewModelScope.coroutineContext.job.cancelAndJoin() }
        Dispatchers.resetMain()
        main.close()
        server.shutdown()
    }

    private suspend fun state(predicate: (ProxyGroupsUiState) -> Boolean): ProxyGroupsUiState =
        withTimeout(5_000) { vm.uiState.first(predicate) }

    private suspend fun loaded() = state { it.groups.size == 2 }

    private suspend fun onMain(action: () -> Unit) = withContext(main) { action() }

    @Test fun `failed refresh keeps the last successful groups`() = runBlocking {
        val initial = loaded()
        failRead = true
        readArrived = CountDownLatch(1)
        onMain { vm.onResume() }
        assertTrue(readArrived.await(3, TimeUnit.SECONDS))
        // Let the real HTTP response complete on the view model dispatcher.
        delay(350)
        assertEquals(initial.groups, vm.uiState.value.groups)
    }

    @Test fun `same group ignores a tap while its first write is in flight`() = runBlocking {
        loaded()
        writeGate = CountDownLatch(1)
        onMain { vm.onSelectNode("G", "B") }
        assertTrue(writeArrived.await(3, TimeUnit.SECONDS))
        onMain { vm.onSelectNode("G", "A"); vm.onSelectNode("H", "B") }
        state { it.groups.any { group -> group.name == "H" && group.now == "B" } }
        assertEquals("A", vm.uiState.value.groups.first { it.name == "G" }.now)
        writeGate!!.countDown()
        state { it.groups.all { group -> group.now == "B" } }
        assertEquals(listOf("G" to "B"), writes.filter { it.first == "G" })
    }

    @Test fun `profile switch blocks old controller reads and writes before reload`() = runBlocking {
        loaded()
        val initialReads = reads.get()
        onMain { selected.value = 2 }
        onMain { vm.onResume(); vm.onSelectNode("G", "B") }
        delay(350)
        assertEquals("old controller PUTs, extra reads and saves", Triple(emptyList<Any>(), 0, emptyList<Any>()),
            Triple(writes.toList(), reads.get() - initialReads, saves.toList()))
    }

    @Test fun `write accepted by old engine never saves under the newly selected profile`() = runBlocking {
        loaded()
        writeGate = CountDownLatch(1)
        onMain { vm.onSelectNode("G", "B") }
        assertTrue(writeArrived.await(3, TimeUnit.SECONDS))
        onMain { selected.value = 2 }
        writeGate!!.countDown()
        delay(350)
        assertTrue("saved to wrong profile: $saves", saves.none { it.first == 2L })
    }

    @Test fun `late read after stop cannot restore the old groups`() = runBlocking {
        loaded()
        readGate = CountDownLatch(1)
        readArrived = CountDownLatch(1)
        onMain { vm.onResume() }
        assertTrue(readArrived.await(3, TimeUnit.SECONDS))
        onMain { vpn.value = BaseService.State.Stopped }
        state { it.state == BaseService.State.Stopped && it.groups.isEmpty() }
        readGate!!.countDown()
        delay(350)
        assertTrue("stopped screen displayed old groups", vm.uiState.value.groups.isEmpty())
    }

    @Test fun `initial failure is retryable after matching profile identity arrives`() = runBlocking {
        loaded()
        onMain { running.value = null }
        val waiting = state { it.waitingForProfile }
        assertTrue(waiting.groups.isEmpty())
        failRead = true
        onMain { selected.value = 2; running.value = 2 }
        val error = state { it.loadFailed && !it.loading }
        assertTrue(error.groups.isEmpty())
        failRead = false
        onMain { vm.onResume() }
        state { it.groups.size == 2 && !it.loadFailed && !it.loading }
        onMain { vm.onSelectNode("G", "B") }
        state { it.groups.any { group -> group.name == "G" && group.now == "B" } && it.pendingGroups.isEmpty() }
        assertEquals(listOf(2L to "B"), saves.toList())
    }

    @Test fun `rejected selection preserves the controller pick and can be retried`() = runBlocking {
        loaded()
        failWrite = true
        onMain { vm.onSelectNode("G", "B") }
        val failed = state { it.selectionFailed && it.pendingGroups.isEmpty() }
        assertEquals("A", failed.groups.first { it.name == "G" }.now)
        assertTrue(saves.isEmpty())
        failWrite = false
        onMain { vm.onSelectNode("G", "B") }
        state { !it.selectionFailed && it.pendingGroups.isEmpty() && it.groups.any { group ->
            group.name == "G" && group.now == "B"
        } }
        assertEquals(listOf(1L to "B"), saves.toList())
    }
}

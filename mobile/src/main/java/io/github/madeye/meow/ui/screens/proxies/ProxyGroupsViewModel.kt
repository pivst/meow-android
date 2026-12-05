package io.github.madeye.meow.ui.screens.proxies

import androidx.compose.runtime.Immutable
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import io.github.madeye.meow.analytics.Analytics
import io.github.madeye.meow.api.GroupDelayTester
import io.github.madeye.meow.api.MeowApi
import io.github.madeye.meow.api.MeowApiException
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.BaseService
import io.github.madeye.meow.repo.ProfileRepository
import io.github.madeye.meow.ui.screens.home.RouteChanges
import io.github.madeye.meow.ui.screens.providers.proxyDialersFromYaml
import io.github.madeye.meow.vpn.VpnStateRepository
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import timber.log.Timber

@Immutable
data class ProxyNodeUi(
    val name: String,
    val type: String,
    val delay: NodeDelay,
    val selected: Boolean,
    /** The configured front proxy, when this node uses a dialer-proxy chain. */
    val dialer: String? = null,
)

@Immutable
data class ProxyGroupUi(
    val name: String,
    val type: String,
    val now: String,
    val nodes: List<ProxyNodeUi>,
    /** The group's own health-check URL, which its latency test probes with. */
    val testUrl: String? = null,
    /** Share of members tested while a latency test runs; `null` otherwise. */
    val testProgress: Float? = null,
)

@Immutable
data class ProxyGroupsUiState(
    val state: BaseService.State = BaseService.State.Idle,
    val hasProfile: Boolean = false,
    val groups: List<ProxyGroupUi> = emptyList(),
    val expandedGroup: String? = null,
    val waitingForProfile: Boolean = false,
    val loading: Boolean = false,
    val loadFailed: Boolean = false,
    val selectionFailed: Boolean = false,
    val pendingGroups: Set<String> = emptySet(),
)

/**
 * The Proxy Groups tab: the running engine's groups, node picks and latency
 * tests. Groups only exist while the engine is up, so everything here is read
 * from `/proxies` rather than from the profile.
 */
class ProxyGroupsViewModel internal constructor(
    private val vpnState: StateFlow<BaseService.State>,
    private val selectedProfile: Flow<Long?>,
    private val runningProfile: StateFlow<Long?>,
    private val refreshVpn: () -> Unit,
    private val getSelectedId: suspend () -> Long?,
    private val saveSelection: suspend (Long, String) -> Unit,
    private val selectionConfirmed: (String) -> Unit,
    private val api: MeowApi,
    private val profileDialers: suspend (Long) -> Map<String, String>,
) : ViewModel() {
    constructor(
        vpn: VpnStateRepository,
        profiles: ProfileRepository,
        api: MeowApi,
        analytics: Analytics,
        routeChanges: RouteChanges,
    ) : this(
        vpn.state,
        profiles.observeSelected().map { it?.id },
        vpn.runningProfileId,
        vpn::refresh,
        { profiles.getSelected()?.id },
        profiles::saveSelectedProxy,
        { node ->
            routeChanges.notifyChanged()
            analytics.proxyNodeSelect(node)
        },
        api,
        { id ->
            profiles.getById(id)?.yamlContent?.let(::proxyDialersFromYaml).orEmpty()
        },
    )

    private val groups = MutableStateFlow<List<ProxyGroupUi>>(emptyList())
    private val expanded = MutableStateFlow<String?>(null)

    private data class Feedback(
        val waitingForProfile: Boolean = false,
        val loading: Boolean = false,
        val loadFailed: Boolean = false,
        val selectionFailed: Boolean = false,
        val pendingGroups: Set<String> = emptySet(),
    )

    private val feedback = MutableStateFlow(Feedback())
    private var generation = 0L
    private var profileId: Long? = null
    private var loadJob: Job? = null
    private val selectionJobs = HashMap<String, Job>()

    /** Running latency tests by group, laid over [groups] until each ends. */
    private val groupTests = MutableStateFlow<Map<String, GroupTestProgress>>(emptyMap())

    /** One job per group under test. Only touched on the main thread. */
    private val testJobs = HashMap<String, Job>()
    private val delayTester = GroupDelayTester(api)

    val uiState: StateFlow<ProxyGroupsUiState> = combine(
        vpnState,
        selectedProfile.map { it != null },
        combine(groups, groupTests) { list, tests -> list.withTests(tests) },
        expanded,
        feedback,
    ) { state, hasProfile, groupList, expandedGroup, status ->
        ProxyGroupsUiState(
            state = state,
            hasProfile = hasProfile,
            groups = groupList,
            expandedGroup = expandedGroup,
            waitingForProfile = status.waitingForProfile,
            loading = status.loading,
            loadFailed = status.loadFailed,
            selectionFailed = status.selectionFailed,
            pendingGroups = status.pendingGroups,
        )
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), ProxyGroupsUiState())

    init {
        viewModelScope.launch {
            combine(vpnState, selectedProfile, runningProfile, ::Triple)
                .distinctUntilChanged()
                .collect { (state, selected, running) ->
                    generation++
                    profileId = selected
                    loadJob?.cancel()
                    loadJob = null
                    selectionJobs.values.toList().forEach { it.cancel() }
                    selectionJobs.clear()
                    testJobs.values.toList().forEach { it.cancel() }
                    testJobs.clear()
                    groupTests.value = emptyMap()
                    groups.value = emptyList()
                    expanded.value = null
                    feedback.value = Feedback(
                        waitingForProfile = state == BaseService.State.Connected &&
                            selected != null && selected != running,
                    )
                    loadGroups()
                }
        }
    }

    private fun activeProfileId(): Long? = profileId?.takeIf {
        vpnState.value == BaseService.State.Connected && runningProfile.value == it
    }

    private fun isCurrent(owner: Long, epoch: Long): Boolean =
        generation == epoch && activeProfileId() == owner

    /**
     * Every time the tab shows, not only on app resume: a route-mode switch on
     * Home decides whether GLOBAL is listed, and the `:vpn` process may have
     * been killed while backgrounded.
     */
    fun onResume() {
        refreshVpn()
        loadGroups()
    }

    fun onToggleExpanded(group: String) {
        expanded.value = if (expanded.value == group) null else group
    }

    fun onSelectNode(group: String, node: String) {
        val owner = activeProfileId() ?: return
        if (group in selectionJobs || groups.value.none { row ->
                row.name == group && row.nodes.any { it.name == node }
            }
        ) return

        val epoch = generation
        feedback.update { it.copy(selectionFailed = false, pendingGroups = it.pendingGroups + group) }
        val job = viewModelScope.launch(start = CoroutineStart.LAZY) {
            try {
                if (getSelectedId() != owner || !isCurrent(owner, epoch)) return@launch
                try {
                    api.selectProxy(group, node)
                    if (!isCurrent(owner, epoch)) return@launch
                    // Persist the pick against the engine that accepted it.
                    saveSelection(owner, node)
                    selectionConfirmed(node)
                } catch (e: IOException) {
                    Timber.w(e, "selecting proxy failed")
                    if (isCurrent(owner, epoch)) feedback.update { it.copy(selectionFailed = true) }
                }
                if (!isCurrent(owner, epoch)) return@launch
                // Another group's write or a refresh can replace this readback.
                // Wait for the newest fetch before allowing another tap here.
                var readback = loadGroups()
                while (readback != null) {
                    readback.join()
                    val latest = loadJob
                    if (!isCurrent(owner, epoch) || latest === readback) break
                    readback = latest
                }
            } finally {
                if (epoch == generation) {
                    selectionJobs.remove(group)
                    feedback.update { it.copy(pendingGroups = it.pendingGroups - group) }
                }
            }
        }
        selectionJobs[group] = job
        job.start()
    }

    /**
     * Latency-tests every member of [group], filling each row in as its probe
     * lands (see [GroupDelayTester]). A test already running for the group is
     * restarted rather than joined; other groups' tests carry on.
     */
    fun onTestGroup(group: String) {
        if (activeProfileId() == null) return
        val target = groups.value.firstOrNull { it.name == group } ?: return
        testJobs.remove(group)?.cancel()
        val members = target.nodes.map { it.name }
        groupTests.update { it + (group to GroupTestProgress.start(members)) }
        // Lazy so the job is registered before its body can reach `finally`.
        val job = viewModelScope.launch(start = CoroutineStart.LAZY) {
            val self = coroutineContext.job
            try {
                delayTester.test(group, target.type, members, target.testUrl).collect { result ->
                    groupTests.update { tests ->
                        val progress = tests[group] ?: return@update tests
                        tests + (group to progress.withResult(result))
                    }
                }
                // The engine kept every result as history (and an url-test
                // group its new pick); reload before dropping the overlay so
                // rows don't flash their pre-test values in between.
                loadGroups()?.join()
            } finally {
                // A superseded run must leave its successor's state alone.
                if (testJobs[group] === self) {
                    testJobs.remove(group)
                    groupTests.update { it - group }
                }
            }
        }
        testJobs[group] = job
        job.start()
    }

    private fun loadGroups(): Job? {
        val owner = activeProfileId() ?: return null
        val epoch = generation
        loadJob?.cancel()
        feedback.update { it.copy(loading = true) }
        val job = viewModelScope.launch(start = CoroutineStart.LAZY) {
            try {
                if (getSelectedId() != owner || !isCurrent(owner, epoch)) return@launch
                // Read first: the mode decides whether GLOBAL is listed.
                val mode = loadRouteMode()
                val dialers = loadDialers(owner)
                if (!isCurrent(owner, epoch)) return@launch
                val result = api.proxies()
                val loaded = result.visibleGroups(mode).map { group ->
                    ProxyGroupUi(
                        name = group.name,
                        type = group.type,
                        now = group.now,
                        testUrl = group.testUrl,
                        nodes = group.all.map { nodeName ->
                            val node = result.proxies[nodeName]
                            // Members can be groups themselves (every one of
                            // GLOBAL's is); those live in the other map.
                            val member = result.groups[nodeName]
                            ProxyNodeUi(
                                name = nodeName,
                                type = node?.type ?: member?.type.orEmpty(),
                                delay = NodeDelay.fromHistory(node?.history ?: member?.history.orEmpty()),
                                selected = nodeName == group.now,
                                dialer = dialers[nodeName],
                            )
                        }.sortedForGroup(group.type),
                    )
                }
                if (isCurrent(owner, epoch)) {
                    groups.value = loaded
                    feedback.update { it.copy(loadFailed = false) }
                }
            } catch (e: IOException) {
                Timber.w(e, "loading proxy groups failed")
                if (isCurrent(owner, epoch)) feedback.update { it.copy(loadFailed = true) }
            } finally {
                if (loadJob === coroutineContext.job) feedback.update { it.copy(loading = false) }
            }
        }
        loadJob = job
        job.start()
        return job
    }

    private suspend fun loadDialers(owner: Long): Map<String, String> = try {
        profileDialers(owner)
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        Timber.w(e, "loading proxy dialers failed")
        emptyMap()
    }

    private suspend fun loadRouteMode(): RouteMode? = try {
        api.configs().routeMode
    } catch (e: MeowApiException) {
        Timber.w(e, "loading route mode failed")
        null
    }
}

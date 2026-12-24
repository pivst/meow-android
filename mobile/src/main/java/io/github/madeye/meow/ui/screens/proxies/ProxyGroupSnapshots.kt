package io.github.madeye.meow.ui.screens.proxies

/** Last successful group list for the selected profile while the VPN is connected. */
internal class ProxyGroupSnapshots {
    data class Snapshot(
        val profileId: Long? = null,
        val groups: List<ProxyGroupUi> = emptyList(),
        val refreshFailed: Boolean = false,
    )

    var current = Snapshot()
        private set
    private var connectedSession: Long? = null
    private var revision = 0L

    fun updateProfile(running: Long?, selected: Long?, session: Long = 0L): Boolean {
        // A rejected selection stays in Room without restarting the controller.
        val profileId = selected.takeIf { it == running }
        val sessionChanged = connectedSession != null && connectedSession != session
        connectedSession = if (profileId != null) session else null
        if (current.profileId == profileId && !sessionChanged) return false
        revision++
        current = Snapshot(profileId)
        return true
    }

    fun beginRefresh(): Long = ++revision

    fun finishRefresh(ticket: Long, groups: List<ProxyGroupUi>?): Boolean {
        if (ticket != revision || current.profileId == null) return false
        current = if (groups == null) {
            current.copy(refreshFailed = true)
        } else {
            current.copy(groups = groups, refreshFailed = false)
        }
        return true
    }
}

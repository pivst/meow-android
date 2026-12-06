package io.github.madeye.meow.net

/** Tracks physical candidates without mistaking a VPN for its own upstream. */
internal class PhysicalNetworkSelection<T>(private val priority: (T) -> Int = { 0 }) {
    data class Change<T>(val network: T?)

    private val available = linkedSetOf<T>()
    private var selected: T? = null

    /** Android's best-matching callback replaces the previous best without
     * necessarily reporting it lost. Never retain that superseded candidate. */
    @Synchronized
    fun bestAvailable(network: T): Change<T>? {
        available.clear()
        available.add(network)
        return select(network)
    }

    @Synchronized
    fun contains(network: T): Boolean = network in available

    @Synchronized
    fun capabilitiesChanged(network: T, physicalDefault: T?): Change<T>? {
        if (network !in available) return null
        return select(preferred(physicalDefault))
    }

    @Synchronized
    fun available(network: T, physicalDefault: T?): Change<T>? {
        available.add(network)
        return select(preferred(physicalDefault))
    }

    @Synchronized
    fun lost(network: T, physicalDefault: T?): Change<T>? {
        available.remove(network)
        if (selected != network) return null
        return select(preferred(physicalDefault))
    }

    private fun preferred(physicalDefault: T?): T? {
        if (physicalDefault != null && physicalDefault in available) return physicalDefault
        // The VPN hides the default. Keep the current network when priorities tie.
        var best = selected?.takeIf { it in available }
        for (candidate in available) {
            if (best == null || priority(candidate) > priority(best)) best = candidate
        }
        return best
    }

    private fun select(network: T?): Change<T>? {
        if (network == selected) return null
        selected = network
        return Change(network)
    }
}

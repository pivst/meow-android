package io.github.madeye.meow.bg

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.annotation.RequiresApi
import io.github.madeye.meow.traffic.TrafficNetwork
import java.net.InetAddress
import java.net.Inet6Address
import java.net.NetworkInterface
import timber.log.Timber

/** A single delivery always describes one physical network. Consumers that only
 * count handovers can ignore identity and link updates within the same generation. */
internal data class PhysicalNetworkSnapshot(
    val network: Network?,
    val generation: Long,
    val capabilities: NetworkCapabilities?,
    val links: LinkProperties?,
    val identity: WifiIdentity,
    val dns: List<String>,
)

internal class PhysicalGeneration<T>(private val onDnsServers: (List<String>) -> Unit = {}) {
    var lastDns: List<String>? = null
        private set

    fun updateDns(servers: List<String>) {
        if (servers == lastDns) return
        lastDns = servers
        onDnsServers(servers)
    }

    fun publish(network: T?, servers: List<String>, onChange: () -> Unit) {
        val moved = moveTo(network)
        // A handover tears down old sockets. Immediate redials need the new DNS.
        if (moved) lastDns = null
        updateDns(servers)
        if (moved) onChange()
    }

    fun stop() {
        lastDns = null
        moveTo(null)
    }

    var current: T? = null
        private set
    var value = 0L
        private set

    // A newly selected candidate may still be waiting for its capabilities.
    // Rechecking permission must not label it with the previous generation.
    fun confirmed(candidate: T?): T? = current?.takeIf { it == candidate }

    fun moveTo(network: T?): Boolean {
        if (network == current) return false
        current = network
        value++
        return true
    }
}

/**
 * Tracks the best physical network on API 28+, and only default handovers below it.
 * Transport/SSID updates are separate from handovers so they do not reset traffic.
 */
internal class DefaultNetwork(
    private val context: Context,
    private val handler: Handler = Handler(Looper.getMainLooper()),
    private val onSnapshot: ((PhysicalNetworkSnapshot) -> Unit)? = null,
    onDnsServers: (List<String>) -> Unit = {},
    private val onNetwork: (Network?, NetworkCapabilities?) -> Unit = { _, _ -> },
) {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var selected: Network? = null
    private val physical = PhysicalGeneration<Network>(onDnsServers)
    private val current get() = physical.current
    private var links: LinkProperties? = null
    private var capabilities: NetworkCapabilities? = null
    private var includeLocation = false
    private val generations = NetworkCallbackGeneration()

    // Android selects one winner. A replacement can arrive without a loss for
    // its predecessor. Discard the old name and DNS together, even while pending.
    @Synchronized private fun available(epoch: Long, network: Network) {
        if (!generations.accepts(epoch) || network == selected) return
        selected = network
        capabilities = null
        links = null
        if (Build.VERSION.SDK_INT < 26) {
            capabilities = safeCapabilities(network)
            links = safeLinkProperties(network)
            publish()
        } else if (network != current) emitSnapshot(WifiIdentity())
    }

    @Synchronized private fun changed(epoch: Long, network: Network, caps: NetworkCapabilities) {
        if (!generations.accepts(epoch) || network != selected) return
        if (links == null) links = safeLinkProperties(network)
        capabilities = caps
        if (Build.VERSION.SDK_INT >= 28 || network != current) publish()
    }

    @Synchronized private fun linkChanged(epoch: Long, network: Network, properties: LinkProperties) {
        if (!generations.accepts(epoch) || network != selected) return
        links = properties
        if (network == current) {
            physical.updateDns(extractSystemDns(properties))
            if (onSnapshot != null && (capabilities != null || Build.VERSION.SDK_INT < 26)) emitIdentity()
        }
    }

    @Synchronized private fun lost(epoch: Long, network: Network) {
        if (!generations.accepts(epoch) || network != selected) return
        selected = null
        capabilities = null
        links = null
        publish()
    }

    private fun publish() {
        physical.publish(selected, extractSystemDns(links)) { onNetwork(selected, capabilities) }
        if (onSnapshot != null) emitIdentity()
    }

    private fun emitIdentity() {
        emitSnapshot(WifiIdentity.read(context, selected, capabilities, includeLocation))
    }

    private fun emitSnapshot(identity: WifiIdentity) {
        val network = physical.confirmed(selected)
        val deliver = onSnapshot ?: return
        val snapshot = PhysicalNetworkSnapshot(
            network, physical.value, capabilities.takeIf { network != null }, links.takeIf { network != null },
            if (network == null) WifiIdentity() else identity,
            if (network == null) emptyList() else physical.lastDns.orEmpty(),
        )
        // Before API 26 the registration overload has no Handler parameter.
        if (Build.VERSION.SDK_INT < 26) handler.post { deliver(snapshot) } else deliver(snapshot)
    }

    private fun safeCapabilities(network: Network): NetworkCapabilities? = try {
        connectivity.getNetworkCapabilities(network)
    } catch (e: RuntimeException) {
        Timber.w(e, "DefaultNetwork: could not read capabilities for $network")
        null
    }

    private fun safeLinkProperties(network: Network): LinkProperties? = try {
        connectivity.getLinkProperties(network)
    } catch (e: RuntimeException) {
        Timber.w(e, "DefaultNetwork: could not read link properties for $network")
        null
    }

    // The flags constructor is API 31. Keep the legacy constructor in its own class.
    private inner class LegacyCallback(private val epoch: Long) : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = available(epoch, network)
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = changed(epoch, network, caps)
        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) =
            linkChanged(epoch, network, linkProperties)
        override fun onLost(network: Network) = lost(epoch, network)
    }

    @RequiresApi(31)
    private inner class BestCallback(private val epoch: Long) : ConnectivityManager.NetworkCallback(
        if (includeLocation) FLAG_INCLUDE_LOCATION_INFO else 0,
    ) {
        override fun onAvailable(network: Network) = available(epoch, network)
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = changed(epoch, network, caps)
        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) =
            linkChanged(epoch, network, linkProperties)
        override fun onLost(network: Network) = lost(epoch, network)
    }

    private val request = NetworkRequest.Builder()
        .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
        .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
        .build()

    @Synchronized fun start(readWifiName: Boolean = false) {
        if (callback != null) return
        includeLocation = readWifiName
        val epoch = generations.start()
        try {
            if (Build.VERSION.SDK_INT >= 31) registerBestMatching(epoch, handler)
            else {
                val next = LegacyCallback(epoch).also { callback = it }
                when {
                    Build.VERSION.SDK_INT >= 28 -> connectivity.requestNetwork(request, next, handler)
                    Build.VERSION.SDK_INT >= 26 -> connectivity.registerDefaultNetworkCallback(next, handler)
                    else -> connectivity.registerDefaultNetworkCallback(next)
                }
            }
        } catch (_: RuntimeException) {
            unregister()
            Timber.w("DefaultNetwork: could not track the physical network")
        }
    }

    @RequiresApi(31)
    private fun registerBestMatching(epoch: Long, handler: Handler) =
        connectivity.registerBestMatchingNetworkCallback(request, BestCallback(epoch).also { callback = it }, handler)

    /** Reregister after access changes while keeping the traffic network stable. */
    @Synchronized fun refreshIdentity(readWifiName: Boolean) {
        if (Build.VERSION.SDK_INT < 28) return
        emitSnapshot(WifiIdentity(isWifi = capabilities?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true))
        if (Build.VERSION.SDK_INT < 31 && callback != null) {
            includeLocation = readWifiName
            if (selected == current) publish()
        } else {
            unregister()
            start(readWifiName)
        }
    }

    @Synchronized fun stop() {
        unregister()
        physical.stop()
    }

    private fun unregister() {
        generations.stop()
        val old = callback
        callback = null
        selected = null
        capabilities = null
        links = null
        if (old != null) {
            try {
                connectivity.unregisterNetworkCallback(old)
            } catch (_: IllegalArgumentException) {
                // Registration may have been refused.
            }
        }
    }
}

/** One registration's late deliveries must not enter the next registration. */
internal class NetworkCallbackGeneration {
    private var epoch = 0L
    private var active = false

    fun start(): Long = (++epoch).also { active = true }
    fun stop() { active = false }
    fun accepts(token: Long): Boolean = active && token == epoch
}

/**
 * Snapshot of the active physical (non-VPN) network's DNS servers at engine
 * start, before [DefaultNetwork] delivers its first callback.
 */
internal fun currentSystemDns(context: Context): List<String> = try {
    val connectivity = context.getSystemService(ConnectivityManager::class.java)
    val active = connectivity.activeNetwork
    val capabilities = active?.let { connectivity.getNetworkCapabilities(it) }
    if (active != null &&
        capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) == true
    ) {
        extractSystemDns(connectivity.getLinkProperties(active))
    } else {
        emptyList()
    }
} catch (e: RuntimeException) {
    Timber.w(e, "DefaultNetwork: could not snapshot system DNS servers")
    emptyList()
}

internal fun extractSystemDns(linkProperties: LinkProperties?): List<String> =
    filterSystemDnsAddresses(linkProperties?.dnsServers.orEmpty()) {
        linkProperties?.interfaceName?.let { name ->
            runCatching { NetworkInterface.getByName(name)?.index }.getOrNull()
        }
    }

internal val TUN_DNS_ROUTERS: Set<InetAddress> = setOf(
    InetAddress.getByName(VpnService.PRIVATE_VLAN4_ROUTER),
    InetAddress.getByName(VpnService.PRIVATE_VLAN6_ROUTER),
)

/**
 * Normalizes physical-network DNS server addresses, dropping loopback,
 * unspecified, multicast, and the VPN's own TUN DNS router addresses so
 * `system` DNS queries can never loop back into tun2socks.
 */
internal fun filterSystemDnsAddresses(
    addresses: Iterable<InetAddress>,
    interfaceIndex: () -> Int? = { null },
): List<String> = addresses.mapNotNull { address ->
    // getByAddress canonicalizes IPv4-mapped IPv6, but loses the zone.
    val ip = InetAddress.getByAddress(address.address)
    if (ip.isLoopbackAddress || ip.isAnyLocalAddress || ip.isMulticastAddress || ip in TUN_DNS_ROUTERS)
        return@mapNotNull null
    val host = ip.hostAddress?.substringBefore('%') ?: return@mapNotNull null
    if (ip !is Inet6Address) return@mapNotNull host
    val scope = (address as? Inet6Address)?.scopeId?.takeIf { it > 0 }
        ?: if (ip.isLinkLocalAddress) interfaceIndex()?.takeIf { it > 0 } ?: return@mapNotNull null else null
    if (scope != null) "$host%$scope" else host
}.distinct()

/** The transports a logbook entry names a network by, in that order. */
internal fun NetworkCapabilities.transportNames(): List<String> = listOfNotNull(
    "Wi-Fi".takeIf { hasTransport(NetworkCapabilities.TRANSPORT_WIFI) },
    "cellular".takeIf { hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) },
    "Ethernet".takeIf { hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) },
)

internal fun NetworkCapabilities.kindName(): String = transportNames().firstOrNull() ?: "network"

/** A network as logbook entries name it: `Wi-Fi 324`. */
internal fun Network.describe(capabilities: NetworkCapabilities?): String =
    "${capabilities?.kindName() ?: "network"} $this"

/** The network as the traffic ledger labels it ([TrafficNetwork]). */
internal fun NetworkCapabilities.ledgerLabel(): String = when {
    hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> TrafficNetwork.WIFI
    hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> TrafficNetwork.CELLULAR
    hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> TrafficNetwork.ETHERNET
    else -> TrafficNetwork.OTHER
}

package space.dualizm.duoray

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiInfo
import android.os.Build
import android.os.Handler
import android.os.Looper
import java.net.Inet6Address

/**
 * Tells Rust which physical network the phone uses: Wi-Fi (with its name
 * when the app may read it), mobile data, another one, or none; the
 * network's handle (a new one is a new network even of the same kind) and
 * whether it has a usable global IPv6 address and default route.
 *
 * Only networks that are not a VPN count. Android lets the app that owns a
 * VPN use it, so the app's own default network is its VPN while connected
 * (its sockets still leave through the physical one): following the default
 * network saw the VPN going away and coming back at every TUN rebuild, as
 * «нет сети» and a new network, and the IPv6 check then rebuilt the TUN
 * again, several times a second (DR-TVT3DY). As in MaterialXray, the
 * physical networks are watched instead, and a change is reported once it
 * settles.
 */
object NetworkWatcher {
    private val handler = Handler(Looper.getMainLooper())
    private var manager: ConnectivityManager? = null
    private var callback: ConnectivityManager.NetworkCallback? = null
    private val capabilities = HashMap<Network, NetworkCapabilities>()
    private val links = HashMap<Network, LinkProperties>()
    private var reported: State? = null

    /** What Rust was told last. */
    private data class State(val kind: Int, val ssid: String?, val handle: Long, val ipv6: Boolean, val ipv6Key: String)

    // A change is looked at once events stop for a moment: switching from
    // Wi-Fi to mobile data takes several callbacks.
    private const val SETTLE_MS = 400L

    // «No network» only once it lasts: the next network is often a second away.
    private const val OFFLINE_MS = 2_000L

    private val evaluate = Runnable { publish(allowOffline = false) }
    private val confirmOffline = Runnable { publish(allowOffline = true) }

    fun start(context: Context) {
        if (callback == null) register(context)
    }

    /** After the location permission changed: Wi-Fi names may be readable now. */
    fun restart(context: Context) {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        callback?.let { runCatching { manager.unregisterNetworkCallback(it) } }
        callback = null
        capabilities.clear()
        links.clear()
        reported = null
        register(context)
    }

    private fun register(context: Context) {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        this.manager = manager
        val request = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        val cb = if (Build.VERSION.SDK_INT >= 31) {
            Physical(ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO)
        } else {
            Physical()
        }
        runCatching { manager.registerNetworkCallback(request, cb, handler) }.onSuccess { callback = cb }
        schedule()
    }

    private fun schedule() {
        handler.removeCallbacks(evaluate)
        handler.postDelayed(evaluate, SETTLE_MS)
    }

    /** The network Android sends the phone's traffic through, as far as an app can tell. */
    private fun current(): Network? {
        // Before the VPN is up the app's default network is the physical one.
        val active = runCatching { manager?.activeNetwork }.getOrNull()
        if (active != null && capabilities[active]?.let(::usable) == true) return active
        // With the VPN up: the one the system prefers, as ConnectivityService
        // ranks them: validated first, then in the foreground (a cellular
        // network kept up behind Wi-Fi is not), then Wi-Fi, Ethernet, cellular.
        return capabilities.entries
            .filter { usable(it.value) }
            .sortedWith(
                compareByDescending<Map.Entry<Network, NetworkCapabilities>> {
                    it.value.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                }
                    .thenByDescending { foreground(it.value) }
                    .thenBy { priority(it.value) },
            )
            .firstOrNull()?.key
    }

    private fun usable(caps: NetworkCapabilities) = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
        !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)

    private fun foreground(caps: NetworkCapabilities) =
        Build.VERSION.SDK_INT < 28 || caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_FOREGROUND)

    private fun priority(caps: NetworkCapabilities) = when {
        caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> 0
        caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> 1
        caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 2
        else -> 3
    }

    private fun publish(allowOffline: Boolean) {
        val network = current()
        val state = if (network == null) {
            State(0, null, 0, false, "")
        } else {
            val caps = capabilities.getValue(network)
            val kind = when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> 1
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 2
                else -> 3
            }
            val ssid = if (kind == 1 && Build.VERSION.SDK_INT >= 29) (caps.transportInfo as? WifiInfo)?.ssid else null
            val lp = links[network] ?: runCatching { manager?.getLinkProperties(network) }.getOrNull()
            val (ipv6, prefix) = globalIpv6(lp)
            State(kind, ssid, network.networkHandle, ipv6, if (ipv6) "${network.networkHandle}:$prefix" else "")
        }
        if (state == reported) return
        if (state.kind == 0 && reported != null && !allowOffline) {
            handler.removeCallbacks(confirmOffline)
            handler.postDelayed(confirmOffline, OFFLINE_MS)
            return
        }
        handler.removeCallbacks(confirmOffline)
        reported = state
        Native.networkChanged(state.kind, state.ssid, state.handle, state.ipv6, state.ipv6Key)
    }

    /** Whether the network has a global IPv6 address and a default route, and that address's prefix. */
    private fun globalIpv6(lp: LinkProperties?): Pair<Boolean, String> {
        if (lp == null) return false to ""
        val global = lp.linkAddresses
            .mapNotNull { it.address as? Inet6Address }
            .filter { !it.isLoopbackAddress && !it.isLinkLocalAddress && !it.isSiteLocalAddress && !it.isMulticastAddress && !isUla(it) }
        val defaultRoute = lp.routes.any { it.isDefaultRoute && it.destination.address is Inet6Address }
        if (global.isEmpty() || !defaultRoute) return false to ""
        val prefix = global.first().hostAddress?.substringBefore("%")?.take(19).orEmpty()
        return true to "${lp.interfaceName.orEmpty()}:$prefix"
    }

    private fun isUla(addr: Inet6Address): Boolean {
        val first = addr.address.firstOrNull()?.toInt()?.and(0xFE) ?: return false
        return first == 0xFC
    }

    private class Physical : ConnectivityManager.NetworkCallback {
        constructor() : super()

        @android.annotation.TargetApi(31)
        constructor(flags: Int) : super(flags)

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            if (callback !== this) return
            capabilities[network] = caps
            schedule()
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            if (callback !== this) return
            links[network] = linkProperties
            schedule()
        }

        override fun onLost(network: Network) {
            if (callback !== this) return
            capabilities.remove(network)
            links.remove(network)
            schedule()
        }
    }
}

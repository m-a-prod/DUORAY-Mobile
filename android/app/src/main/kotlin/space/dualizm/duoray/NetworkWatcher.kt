package space.dualizm.duoray

import android.annotation.TargetApi
import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.wifi.WifiInfo
import android.os.Build
import java.net.Inet6Address

/**
 * Tells Rust which network the phone uses: Wi-Fi (with its name when the
 * app may read it), mobile data, another one, or none, plus whether that
 * network has a usable global IPv6 address and default route. The app is
 * outside its own VPN, so its default network is the real one even while connected.
 */
object NetworkWatcher {
    private var callback: ConnectivityManager.NetworkCallback? = null

    fun start(context: Context) {
        if (callback == null) register(context)
    }

    /** After the location permission changed: Wi-Fi names may be readable now. */
    fun restart(context: Context) {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        callback?.let { runCatching { manager.unregisterNetworkCallback(it) } }
        callback = null
        register(context)
    }

    private fun register(context: Context) {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        val cb = if (Build.VERSION.SDK_INT >= 31) {
            Callback(manager, ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO)
        } else {
            Callback(manager)
        }
        runCatching { manager.registerDefaultNetworkCallback(cb) }.onSuccess { callback = cb }
    }

    private fun hasGlobalIpv6(lp: LinkProperties?): Pair<Boolean, String> {
        if (lp == null) return false to ""
        val globalAddrs = lp.linkAddresses
            .mapNotNull { it.address as? Inet6Address }
            .filter { !it.isLoopbackAddress && !it.isLinkLocalAddress && !it.isSiteLocalAddress && !it.isMulticastAddress && !isUla(it) }
        val hasDefaultRoute = lp.routes.any { route ->
            route.isDefaultRoute && route.destination.address is Inet6Address
        }
        if (globalAddrs.isEmpty() || !hasDefaultRoute) return false to ""
        val prefix = globalAddrs.first().hostAddress?.substringBefore("%")?.take(19).orEmpty()
        return true to "${lp.interfaceName.orEmpty()}:$prefix"
    }

    private fun isUla(addr: Inet6Address): Boolean {
        val first = addr.address.firstOrNull()?.toInt()?.and(0xFE) ?: return false
        return first == 0xFC
    }

    private class Callback : ConnectivityManager.NetworkCallback {
        private val manager: ConnectivityManager

        constructor(manager: ConnectivityManager) : super() {
            this.manager = manager
        }

        @TargetApi(31)
        constructor(manager: ConnectivityManager, flags: Int) : super(flags) {
            this.manager = manager
        }

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            val kind = when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> 1
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 2
                else -> 3
            }
            val ssid = if (kind == 1 && Build.VERSION.SDK_INT >= 29) (caps.transportInfo as? WifiInfo)?.ssid else null
            Native.networkChanged(kind, ssid)
            reportIpv6(network)
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            val (hasV6, key) = hasGlobalIpv6(linkProperties)
            Native.networkIpv6(hasV6, key)
        }

        override fun onLost(network: Network) {
            Native.networkChanged(0, null)
            Native.networkIpv6(false, "")
        }

        private fun reportIpv6(network: Network) {
            val lp = runCatching { manager.getLinkProperties(network) }.getOrNull()
            val (hasV6, key) = hasGlobalIpv6(lp)
            Native.networkIpv6(hasV6, key)
        }
    }
}

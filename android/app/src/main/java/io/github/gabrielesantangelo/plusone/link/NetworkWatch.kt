package io.github.gabrielesantangelo.plusone.link

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.util.Log
import java.net.Inet4Address
import java.net.InetAddress

/** The addresses of the networks the tablet is on (Wi-Fi, Ethernet; never the
 * mobile network nor a VPN), told to the link's core as they change. The core
 * tells them to every PC with a session, over its cable as well: a PC that
 * has the Wi-Fi's address while the cable is in dials it when the cable is
 * out, where multicast (mDNS) does not go. */
class NetworkWatch(context: Context, private val core: LinkCore, private val also: (List<String>) -> Unit = {},
                   /** Something about the networks happened (one came, went, or changed): the caller re-arms what
                    * depends on them (NSD, Bluetooth LE), debounced on its side. */
                   private val onChange: () -> Unit = {}) {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private val known = NetworkAddresses<Network>()
    @Volatile private var registered = false
    @Volatile private var stopped = false
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = onChange()

        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) =
            changed(network, properties.linkAddresses.map { it.address to it.flags })

        override fun onLost(network: Network) = changed(network, null)
    }

    fun start() {
        register()
    }

    private fun register() {
        if (stopped) return
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()
        try {
            connectivity.registerNetworkCallback(request, callback)
            registered = true
        } catch (e: Exception) {  // no permission, say: the PC finds the tablet as it did; tried again by refresh()
            Log.w(LinkCore.TAG, "link: the networks not watched: $e")
        }
    }

    fun stop() {
        stopped = true
        registered = false
        try { connectivity.unregisterNetworkCallback(callback) } catch (e: Exception) { /* not registered */ }
    }

    /** The networks as they are now, read from Android instead of waited for: what a callback missed (the app
     * was frozen, or asleep for days and woken on another network) is told now. force: told to the PCs
     * even if the list is the same (a core that can: they dial again). */
    @Suppress("DEPRECATION")  // allNetworks: every Wi-Fi and Ethernet one is wanted, not only the default
    fun refresh(force: Boolean = false) {
        if (stopped) return
        if (!registered) register()
        val now = LinkedHashMap<Network, List<String>>()
        try {
            for (network in connectivity.allNetworks) {
                val capabilities = connectivity.getNetworkCapabilities(network) ?: continue
                if (!wanted(capabilities)) continue
                val properties = connectivity.getLinkProperties(network) ?: continue
                now[network] = usable(properties.linkAddresses.map { it.address to it.flags })
            }
        } catch (e: Exception) {
            Log.w(LinkCore.TAG, "link: the networks not read: $e")
            return
        }
        push(known.replace(now), force)
    }

    private fun changed(network: Network, addresses: List<Pair<InetAddress, Int>>?) {
        val told = if (addresses == null) known.remove(network) else known.put(network, usable(addresses))
        push(told, false)
        onChange()
    }

    private fun push(told: List<String>, force: Boolean) = synchronized(this) {
        try { core.setAddresses(told, force) } catch (e: Exception) { Log.w(LinkCore.TAG, "link: addresses: $e") }
        also(told)
    }

    private fun wanted(capabilities: NetworkCapabilities) =
        (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) &&
            capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
            capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_TRUSTED) &&
            capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)

    companion object {
        /** What a PC may dial: IPv4 only (the link listens on 0.0.0.0: an IPv6 address
         * was told and refused on the first live try), not loopback or link-local. */
        fun usable(addresses: List<Pair<InetAddress, Int>>): List<String> = addresses.filter { (address, _) ->
            address is Inet4Address &&
                !(address.isLoopbackAddress || address.isLinkLocalAddress || address.isAnyLocalAddress || address.isMulticastAddress)
        }.mapNotNull { (address, _) -> address.hostAddress }

        /** Each once, IPv4 first. */
        fun order(addresses: List<String>): List<String> {
            val unique = addresses.distinct()
            return unique.filter { !it.contains(':') } + unique.filter { it.contains(':') }
        }
    }
}

/** What each network (Wi-Fi, Ethernet) has: the addresses told, all of them, in order (NetworkWatch). */
class NetworkAddresses<K> {
    private val known = LinkedHashMap<K, List<String>>()

    /** key's addresses now: the whole list. */
    fun put(key: K, addresses: List<String>): List<String> = synchronized(known) {
        known[key] = addresses
        NetworkWatch.order(known.values.flatten())
    }

    /** key is gone: the whole list. */
    fun remove(key: K): List<String> = synchronized(known) {
        known.remove(key)
        NetworkWatch.order(known.values.flatten())
    }

    /** These are all the networks there are (read from Android, whatever callbacks came or did not): the whole list. */
    fun replace(all: Map<K, List<String>>): List<String> = synchronized(known) {
        known.clear()
        known.putAll(all)
        NetworkWatch.order(known.values.flatten())
    }
}

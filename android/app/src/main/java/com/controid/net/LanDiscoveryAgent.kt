package com.controid.net

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log
import com.controid.protocol.ProtocolConstants
import java.io.IOException
import java.net.DatagramPacket
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.MulticastSocket
import java.net.NetworkInterface
import java.net.SocketTimeoutException
import java.security.MessageDigest
import java.util.Collections
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject

data class LocalNetworkSnapshot(
    val lanIp: String?,
    val apIp: String?,
    val allLanIps: List<String>,
    val wifiConnected: Boolean,
    val hotspotActive: Boolean,
    val hotspotSsid: String?,
    val vpnIp: String? = null
)

data class DiscoveredPc(
    val ip: String,
    val port: Int,
    val name: String,
    val pubkeyFp: String?,
    val lastSeenMs: Long
)

/**
 * UDP LAN discovery and local network snapshot tracker (port 55778).
 * Inspects local IPv4 interfaces without root, listens for Linux peers,
 * responds to discovery probes, and tracks ConnectivityManager changes.
 */
class LanDiscoveryAgent(
    context: Context,
    private val scope: CoroutineScope,
    private val tcpPort: Int = ProtocolConstants.DEFAULT_PORT,
    private val udpPort: Int = DEFAULT_DISCOVERY_PORT,
    private val pairedPublicKeyProvider: () -> ByteArray? = { null },
    private val hotspotActiveProvider: () -> Boolean = { false },
    private val hotspotSsidProvider: () -> String? = { null },
    private val onLocalNetworkChanged: (LocalNetworkSnapshot) -> Unit = {},
    private val onDiscoveredPcsChanged: (List<DiscoveredPc>) -> Unit = {}
) {
    private val appContext = context.applicationContext
    private val running = AtomicBoolean(false)
    private val callbackRegistered = AtomicBoolean(false)
    private val sendLock = Any()
    private val snapshotLock = Any()
    private val multicastLockGuard = Any()

    private val activeWifiNetworks = ConcurrentHashMap.newKeySet<Network>()
    private val discoveredPcsMap = ConcurrentHashMap<String, DiscoveredPc>()

    private val _networkSnapshot = MutableStateFlow(
        LocalNetworkSnapshot(
            lanIp = null,
            apIp = null,
            allLanIps = emptyList(),
            wifiConnected = false,
            hotspotActive = false,
            hotspotSsid = null
        )
    )
    val networkSnapshot: StateFlow<LocalNetworkSnapshot> = _networkSnapshot.asStateFlow()

    private val _discoveredPcs = MutableStateFlow<List<DiscoveredPc>>(emptyList())
    val discoveredPcs: StateFlow<List<DiscoveredPc>> = _discoveredPcs.asStateFlow()

    @Volatile
    private var udpSocket: MulticastSocket? = null

    @Volatile
    private var udpLoopJob: Job? = null

    @Volatile
    private var networkChangeAnnounceJob: Job? = null

    @Volatile
    private var multicastLock: WifiManager.MulticastLock? = null
    private var multicastLockHolders: Int = 0

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            updateWifiNetworkTracking(network)
            handleNetworkCallbackEvent()
        }

        override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) {
            if (networkCapabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                activeWifiNetworks.add(network)
            } else {
                activeWifiNetworks.remove(network)
            }
            handleNetworkCallbackEvent()
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            updateWifiNetworkTracking(network)
            handleNetworkCallbackEvent()
        }

        override fun onLost(network: Network) {
            activeWifiNetworks.remove(network)
            handleNetworkCallbackEvent()
        }
    }

    fun start() {
        if (!running.compareAndSet(false, true)) return
        refreshSnapshot()
        registerNetworkCallback()
        udpLoopJob = scope.launch(Dispatchers.IO) {
            runUdpLoop()
        }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        unregisterNetworkCallback()
        networkChangeAnnounceJob?.cancel()
        networkChangeAnnounceJob = null
        udpLoopJob?.cancel()
        udpLoopJob = null
        closeSocket()
        forceReleaseMulticastLock()
        activeWifiNetworks.clear()
        discoveredPcsMap.clear()
        _discoveredPcs.value = emptyList()
    }

    fun refreshSnapshot(): LocalNetworkSnapshot {
        val previous = _networkSnapshot.value
        val inspected = inspectLocalNetwork()
        synchronized(snapshotLock) {
            _networkSnapshot.value = inspected.snapshot
        }
        if (inspected.snapshot != previous) {
            onLocalNetworkChanged(inspected.snapshot)
            val linkChanged = inspected.snapshot.lanIp != previous.lanIp ||
                inspected.snapshot.allLanIps != previous.allLanIps ||
                inspected.snapshot.wifiConnected != previous.wifiConnected ||
                inspected.snapshot.apIp != previous.apIp
            if (linkChanged && running.get()) {
                rejoinMulticastGroupBestEffort()
                if (inspected.snapshot.allLanIps.isEmpty() && inspected.snapshot.apIp == null) {
                    if (discoveredPcsMap.isNotEmpty()) {
                        discoveredPcsMap.clear()
                        publishDiscoveredPcs(notify = true)
                    }
                }
            }
        }
        return inspected.snapshot
    }

    fun triggerDiscoveryAndConnect() {
        if (!running.get()) return
        scope.launch(Dispatchers.IO) {
            acquireMulticastLock()
            try {
                refreshSnapshot()
                sendProbeBurst(requestConnect = true)
                delay(CONNECT_BURST_SECOND_DELAY_MS)
                if (running.get() && isActive) {
                    sendProbeBurst(requestConnect = true)
                }
                delay(MULTICAST_LOCK_HOLD_TAIL_MS)
            } finally {
                releaseMulticastLock()
            }
        }
    }

    fun buildNetworkInfoJson(): ByteArray {
        val snap = refreshSnapshot()
        val obj = JSONObject()
            .put("lan_ip", snap.lanIp.orEmpty())
            .put("ap_ip", snap.apIp.orEmpty())
            .put("vpn_ip", snap.vpnIp.orEmpty())
            .put("port", tcpPort)
            .put("wifi", snap.wifiConnected)
            .put("ap", snap.hotspotActive)
            .put("ssid", snap.hotspotSsid.orEmpty())
        return obj.toString().toByteArray(Charsets.UTF_8)
    }

    private fun handleNetworkCallbackEvent() {
        val previous = _networkSnapshot.value
        val current = refreshSnapshot()
        val networkChanged = current.lanIp != previous.lanIp ||
            current.allLanIps != previous.allLanIps ||
            current.wifiConnected != previous.wifiConnected ||
            current.apIp != previous.apIp
        if (networkChanged && running.get() && (current.allLanIps.isNotEmpty() || current.apIp != null)) {
            scheduleNetworkChangeAnnounce()
        }
    }

    private fun scheduleNetworkChangeAnnounce() {
        networkChangeAnnounceJob?.cancel()
        networkChangeAnnounceJob = scope.launch(Dispatchers.IO) {
            delay(NETWORK_CHANGE_DEBOUNCE_MS)
            if (!running.get() || !isActive) return@launch
            acquireMulticastLock()
            try {
                refreshSnapshot()
                sendProbeBurst(requestConnect = false)
                delay(NETWORK_CHANGE_LOCK_TAIL_MS)
            } finally {
                releaseMulticastLock()
            }
        }
    }

    private fun updateWifiNetworkTracking(network: Network) {
        val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        val caps = runCatching { cm.getNetworkCapabilities(network) }.getOrNull()
        if (caps != null && caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
            activeWifiNetworks.add(network)
        } else {
            activeWifiNetworks.remove(network)
        }
    }

    private fun registerNetworkCallback() {
        if (!callbackRegistered.compareAndSet(false, true)) return
        val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: run {
            callbackRegistered.set(false)
            return
        }
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()
        runCatching {
            cm.registerNetworkCallback(request, networkCallback)
        }.onFailure { err ->
            callbackRegistered.set(false)
            Log.w(TAG, "Failed registering ConnectivityManager NetworkCallback: ${err.message}")
        }
    }

    private fun unregisterNetworkCallback() {
        if (!callbackRegistered.compareAndSet(true, false)) return
        val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        runCatching { cm.unregisterNetworkCallback(networkCallback) }
    }

    private suspend fun runUdpLoop() {
        val buf = ByteArray(RECV_BUFFER_BYTES)
        while (running.get() && scope.isActive) {
            val socket = openDiscoverySocket()
            if (socket == null) {
                delay(SOCKET_RETRY_DELAY_MS)
                continue
            }
            udpSocket = socket
            rejoinMulticastGroupBestEffort(socket)

            try {
                while (running.get() && scope.isActive) {
                    val packet = DatagramPacket(buf, buf.size)
                    try {
                        socket.receive(packet)
                        handleIncomingPacket(packet, socket)
                    } catch (_: SocketTimeoutException) {
                        pruneStaleDiscoveredPcs()
                    }
                }
            } catch (_: CancellationException) {
                break
            } catch (e: IOException) {
                if (running.get()) {
                    Log.w(TAG, "UDP discovery receive loop reset: ${e.message}")
                }
            } finally {
                if (udpSocket === socket) {
                    udpSocket = null
                }
                runCatching { socket.close() }
            }

            if (running.get() && scope.isActive) {
                delay(SOCKET_RETRY_DELAY_MS)
            }
        }
    }

    private fun openDiscoverySocket(): MulticastSocket? {
        return try {
            MulticastSocket(null).apply {
                reuseAddress = true
                broadcast = true
                soTimeout = SOCKET_TIMEOUT_MS
                bind(InetSocketAddress(udpPort))
            }
        } catch (e: IOException) {
            Log.w(TAG, "UDP bind :$udpPort failed: ${e.message}")
            null
        }
    }

    private fun rejoinMulticastGroupBestEffort(targetSocket: MulticastSocket? = udpSocket) {
        val sock = targetSocket ?: return
        val group = runCatching { InetAddress.getByName(MULTICAST_ADDR) }.getOrNull() ?: return
        val groupSockAddr = InetSocketAddress(group, udpPort)
        val interfaces = runCatching { NetworkInterface.getNetworkInterfaces() }
            .getOrNull()
            ?.let { Collections.list(it) }
            .orEmpty()

        var joinedAny = false
        for (ni in interfaces) {
            val usable = runCatching { ni.isUp && !ni.isLoopback && !isIgnoredInterface(ni.name) }.getOrDefault(false)
            if (!usable) continue
            val hasIpv4 = runCatching {
                ni.interfaceAddresses.any { ia ->
                    val addr = ia.address
                    addr is Inet4Address && !addr.isLoopbackAddress && !addr.isLinkLocalAddress
                }
            }.getOrDefault(false)
            if (!hasIpv4) continue

            if (runCatching { sock.joinGroup(groupSockAddr, ni) }.isSuccess) {
                joinedAny = true
            }
        }
        if (!joinedAny) {
            @Suppress("DEPRECATION")
            runCatching { sock.joinGroup(group) }
        }
    }

    private fun closeSocket() {
        val sock = udpSocket
        udpSocket = null
        runCatching { sock?.close() }
    }

    private fun handleIncomingPacket(packet: DatagramPacket, socket: MulticastSocket) {
        if (packet.length <= 0 || packet.length > MAX_PACKET_BYTES) return
        val senderAddr = packet.address ?: return
        val senderIp = senderAddr.hostAddress ?: return

        val snap = _networkSnapshot.value
        if (senderAddr.isLoopbackAddress ||
            senderIp == snap.lanIp ||
            senderIp == snap.apIp ||
            senderIp == snap.vpnIp ||
            snap.allLanIps.contains(senderIp)
        ) {
            return
        }

        val text = String(packet.data, packet.offset, packet.length, Charsets.UTF_8)
        val json = runCatching { JSONObject(text) }.getOrNull() ?: return

        if (json.optNullableString("magic") != MAGIC) return
        if (json.optNullableString("role") != ROLE_LINUX) return

        val kind = json.optNullableString("kind") ?: return
        if (kind != KIND_DISCOVER && kind != KIND_ANNOUNCE) return

        val peerPort = json.optInt("tcp_port", ProtocolConstants.DEFAULT_PORT)
            .takeIf { it in 1..65535 } ?: ProtocolConstants.DEFAULT_PORT
        val peerName = json.optNullableString("device_name") ?: senderIp
        val pubkeyFp = json.optNullableString("pubkey_fp")?.lowercase(Locale.US)
        val nowMs = System.currentTimeMillis()

        val updated = DiscoveredPc(
            ip = senderIp,
            port = peerPort,
            name = peerName,
            pubkeyFp = pubkeyFp,
            lastSeenMs = nowMs
        )

        var changed = false
        if (!pubkeyFp.isNullOrBlank()) {
            val it = discoveredPcsMap.entries.iterator()
            while (it.hasNext()) {
                val entry = it.next()
                if (entry.key != senderIp && entry.value.pubkeyFp == pubkeyFp) {
                    it.remove()
                    changed = true
                }
            }
        }

        val previous = discoveredPcsMap.put(senderIp, updated)
        if (previous == null ||
            previous.port != updated.port ||
            previous.name != updated.name ||
            previous.pubkeyFp != updated.pubkeyFp
        ) {
            changed = true
        }
        if (changed) {
            publishDiscoveredPcs(notify = true)
        }

        if (kind == KIND_DISCOVER) {
            val announceBytes = buildDiscoveryPayload(kind = KIND_ANNOUNCE, requestConnect = false)
            sendDatagram(socket, announceBytes, senderAddr, packet.port)
            if (packet.port != udpPort) {
                sendDatagram(socket, announceBytes, senderAddr, udpPort)
            }
        }
    }

    private fun pruneStaleDiscoveredPcs() {
        if (discoveredPcsMap.isEmpty()) return
        val cutoff = System.currentTimeMillis() - DISCOVERED_PC_TTL_MS
        var removed = false
        val it = discoveredPcsMap.entries.iterator()
        while (it.hasNext()) {
            if (it.next().value.lastSeenMs < cutoff) {
                it.remove()
                removed = true
            }
        }
        if (removed) {
            publishDiscoveredPcs(notify = true)
        }
    }

    private fun publishDiscoveredPcs(notify: Boolean) {
        val sorted = discoveredPcsMap.values
            .sortedWith(compareByDescending<DiscoveredPc> { it.lastSeenMs }.thenBy { it.name })
        _discoveredPcs.value = sorted
        if (notify) {
            onDiscoveredPcsChanged(sorted)
        }
    }

    private fun sendProbeBurst(requestConnect: Boolean) {
        val inspected = inspectLocalNetwork()
        synchronized(snapshotLock) {
            val previous = _networkSnapshot.value
            if (inspected.snapshot != previous) {
                _networkSnapshot.value = inspected.snapshot
                onLocalNetworkChanged(inspected.snapshot)
            }
        }

        val targets = LinkedHashSet<InetAddress>()
        runCatching { InetAddress.getByName(MULTICAST_ADDR) }.getOrNull()?.let { targets.add(it) }
        runCatching { InetAddress.getByName(BROADCAST_ADDR) }.getOrNull()?.let { targets.add(it) }
        targets.addAll(inspected.subnetBroadcasts)
        for (pcIp in discoveredPcsMap.keys) {
            runCatching { InetAddress.getByName(pcIp) }.getOrNull()?.let { targets.add(it) }
        }

        if (targets.isEmpty()) return

        val discoverBytes = buildDiscoveryPayload(kind = KIND_DISCOVER, requestConnect = requestConnect)
        val announceBytes = buildDiscoveryPayload(kind = KIND_ANNOUNCE, requestConnect = requestConnect)
        val socket = udpSocket

        for (target in targets) {
            sendDatagram(socket, discoverBytes, target, udpPort)
            sendDatagram(socket, announceBytes, target, udpPort)
        }
    }

    private fun sendDatagram(
        socket: MulticastSocket?,
        payload: ByteArray,
        address: InetAddress,
        port: Int
    ) {
        if (port !in 1..65535) return
        val packet = DatagramPacket(payload, payload.size, address, port)
        synchronized(sendLock) {
            if (socket != null && !socket.isClosed) {
                runCatching { socket.send(packet) }
                    .onFailure { err ->
                        Log.d(TAG, "UDP send to ${address.hostAddress}:$port failed: ${err.message}")
                    }
            } else {
                runCatching {
                    MulticastSocket().use { temp ->
                        temp.broadcast = true
                        temp.send(packet)
                    }
                }
            }
        }
    }

    private fun buildDiscoveryPayload(kind: String, requestConnect: Boolean): ByteArray {
        val snap = _networkSnapshot.value
        val pairedFp = runCatching { pairedPublicKeyProvider()?.let(::sha256FingerprintHex32) }.getOrNull()
        val lanIps = LinkedHashSet<String>(snap.allLanIps.size + 1).apply {
            addAll(snap.allLanIps)
            snap.apIp?.takeIf { it.isNotBlank() }?.let { add(it) }
        }.toList()

        val rawName = Build.MODEL?.takeIf { it.isNotBlank() } ?: "Android"
        val tsMs = System.currentTimeMillis()

        fun encode(name: String, ips: List<String>): ByteArray {
            val obj = JSONObject()
                .put("magic", MAGIC)
                .put("kind", kind)
                .put("role", ROLE_ANDROID)
                .put("tcp_port", tcpPort)
                .put("device_name", name)
                .put("pubkey_fp", JSONObject.NULL)
                .put("paired_fp", pairedFp ?: JSONObject.NULL)
                .put("lan_ips", JSONArray(ips))
                .put("hotspot_active", snap.hotspotActive)
                .put("hotspot_ssid", snap.hotspotSsid ?: JSONObject.NULL)
                .put("request_connect", requestConnect)
                .put("ts_ms", tsMs)
            return obj.toString().toByteArray(Charsets.UTF_8)
        }

        var encoded = encode(rawName, lanIps)
        if (encoded.size <= MAX_PACKET_BYTES) return encoded

        val shortName = rawName.take(48)
        encoded = encode(shortName, lanIps.take(4))
        if (encoded.size <= MAX_PACKET_BYTES) return encoded

        return encode(shortName.take(16), lanIps.take(1))
    }

    private data class LanEntry(
        val ifName: String,
        val address: Inet4Address,
        val ip: String
    )

    private data class InspectedNetwork(
        val snapshot: LocalNetworkSnapshot,
        val subnetBroadcasts: List<InetAddress>
    )

    private fun inspectLocalNetwork(): InspectedNetwork {
        val hotspotActive = runCatching { hotspotActiveProvider() }.getOrDefault(false)
        val hotspotSsid = runCatching { hotspotSsidProvider()?.takeIf { it.isNotBlank() } }.getOrNull()

        val lanEntries = ArrayList<LanEntry>()
        val vpnIps = ArrayList<Pair<Inet4Address, String>>()
        val subnetBroadcasts = LinkedHashSet<InetAddress>()
        var apIp: String? = null
        var apIpRfc1918 = false

        val interfaces = runCatching { NetworkInterface.getNetworkInterfaces() }
            .getOrNull()
            ?.let { Collections.list(it) }
            .orEmpty()

        for (ni in interfaces) {
            val usable = runCatching { ni.isUp && !ni.isLoopback }.getOrDefault(false)
            if (!usable) continue

            val lowerName = ni.name?.lowercase(Locale.US) ?: continue
            val isVpnIf = lowerName.startsWith("tun") ||
                lowerName.startsWith("wg") ||
                lowerName.startsWith("tailscale")
            if (isVpnIf) {
                val ifaceAddrs = runCatching { ni.interfaceAddresses }.getOrNull().orEmpty()
                for (ia in ifaceAddrs) {
                    val addr = ia.address
                    if (addr !is Inet4Address || addr.isLoopbackAddress || addr.isLinkLocalAddress) continue
                    val ip = addr.hostAddress ?: continue
                    if (ip.startsWith("169.254.")) continue
                    vpnIps.add(addr to ip)
                }
                continue
            }
            if (isIgnoredInterface(lowerName)) continue

            val isApIf = lowerName.startsWith("ap") ||
                lowerName.startsWith("swlan") ||
                lowerName.startsWith("softap") ||
                (hotspotActive && (lowerName == "wlan1" || lowerName == "wlan2"))

            val ifaceAddrs = runCatching { ni.interfaceAddresses }.getOrNull().orEmpty()
            for (ia in ifaceAddrs) {
                val addr = ia.address
                if (addr !is Inet4Address || addr.isLoopbackAddress || addr.isLinkLocalAddress) continue
                val ip = addr.hostAddress ?: continue
                if (ip.startsWith("169.254.")) continue

                ia.broadcast?.let { bcast ->
                    if (!bcast.isLoopbackAddress && !bcast.isLinkLocalAddress) {
                        subnetBroadcasts.add(bcast)
                    }
                }

                if (isApIf) {
                    val isPrivate = addr.isSiteLocalAddress
                    if (apIp == null || (!apIpRfc1918 && isPrivate)) {
                        apIp = ip
                        apIpRfc1918 = isPrivate
                    }
                } else {
                    lanEntries.add(LanEntry(lowerName, addr, ip))
                }
            }
        }

        val preferredVpnIp = vpnIps.firstOrNull { isRfc6598(it.first) }?.second
            ?: vpnIps.firstOrNull()?.second

        val allLanIps = lanEntries.map { it.ip }.distinct()
        val preferredLanIp = lanEntries.firstOrNull { it.ifName == "wlan0" && it.address.isSiteLocalAddress }?.ip
            ?: lanEntries.firstOrNull { it.ifName.startsWith("wlan") && it.address.isSiteLocalAddress }?.ip
            ?: lanEntries.firstOrNull { it.address.isSiteLocalAddress }?.ip
            ?: lanEntries.firstOrNull { it.ifName == "wlan0" }?.ip
            ?: allLanIps.firstOrNull()

        val wifiConnected = activeWifiNetworks.isNotEmpty() ||
            hasActiveWifiCapabilityFallback() ||
            (!hotspotActive && lanEntries.any { it.ifName.startsWith("wlan") })

        val snapshot = LocalNetworkSnapshot(
            lanIp = preferredLanIp,
            apIp = apIp,
            allLanIps = allLanIps,
            wifiConnected = wifiConnected,
            hotspotActive = hotspotActive,
            hotspotSsid = hotspotSsid,
            vpnIp = preferredVpnIp
        )
        return InspectedNetwork(snapshot, subnetBroadcasts.toList())
    }

    private fun isRfc6598(addr: Inet4Address): Boolean {
        val bytes = addr.address
        return bytes.size == 4 &&
            (bytes[0].toInt() and 0xFF) == 100 &&
            (bytes[1].toInt() and 0xFF) in 64..127
    }

    private fun hasActiveWifiCapabilityFallback(): Boolean {
        val cm = appContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return false
        val active = runCatching { cm.activeNetwork }.getOrNull() ?: return false
        val caps = runCatching { cm.getNetworkCapabilities(active) }.getOrNull() ?: return false
        return caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
    }

    private fun isIgnoredInterface(lowerName: String): Boolean {
        return lowerName.startsWith("lo") ||
            lowerName.startsWith("rmnet") ||
            lowerName.startsWith("ccmni") ||
            lowerName.startsWith("pdp") ||
            lowerName.startsWith("dummy") ||
            lowerName.startsWith("tun") ||
            lowerName.startsWith("tap") ||
            lowerName.startsWith("ppp") ||
            lowerName.startsWith("wg") ||
            lowerName.startsWith("tailscale")
    }

    private fun acquireMulticastLock() {
        synchronized(multicastLockGuard) {
            if (multicastLockHolders == 0) {
                val lock = multicastLock ?: run {
                    val wm = appContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                    wm?.createMulticastLock("ControidLanDiscovery")?.apply {
                        setReferenceCounted(false)
                    }.also { multicastLock = it }
                }
                runCatching {
                    if (lock != null && !lock.isHeld) {
                        lock.acquire()
                    }
                }
            }
            multicastLockHolders += 1
        }
    }

    private fun releaseMulticastLock() {
        synchronized(multicastLockGuard) {
            if (multicastLockHolders > 0) {
                multicastLockHolders -= 1
            }
            if (multicastLockHolders == 0) {
                runCatching {
                    if (multicastLock?.isHeld == true) {
                        multicastLock?.release()
                    }
                }
            }
        }
    }

    private fun forceReleaseMulticastLock() {
        synchronized(multicastLockGuard) {
            multicastLockHolders = 0
            runCatching {
                if (multicastLock?.isHeld == true) {
                    multicastLock?.release()
                }
            }
        }
    }

    private fun JSONObject.optNullableString(key: String): String? {
        if (!has(key) || isNull(key)) return null
        return optString(key).takeIf { it.isNotBlank() }
    }

    companion object {
        private const val TAG = "LanDiscoveryAgent"

        const val MAGIC = "CONTROID_DISC_V1"
        const val DEFAULT_DISCOVERY_PORT = 55778
        const val MULTICAST_ADDR = "239.255.77.77"
        const val BROADCAST_ADDR = "255.255.255.255"
        private const val MAX_PACKET_BYTES = 1024
        private const val RECV_BUFFER_BYTES = 2048
        private const val SOCKET_TIMEOUT_MS = 10_000
        private const val SOCKET_RETRY_DELAY_MS = 2_000L
        private const val CONNECT_BURST_SECOND_DELAY_MS = 400L
        private const val MULTICAST_LOCK_HOLD_TAIL_MS = 2_600L
        private const val NETWORK_CHANGE_DEBOUNCE_MS = 250L
        private const val NETWORK_CHANGE_LOCK_TAIL_MS = 1_500L
        private const val DISCOVERED_PC_TTL_MS = 180_000L

        private const val KIND_DISCOVER = "discover"
        private const val KIND_ANNOUNCE = "announce"
        private const val ROLE_ANDROID = "android"
        private const val ROLE_LINUX = "linux"

        private val HEX_CHARS = "0123456789abcdef".toCharArray()

        fun sha256FingerprintHex32(pubkey: ByteArray): String? {
            if (pubkey.size != 32) return null
            val digest = MessageDigest.getInstance("SHA-256").digest(pubkey)
            val chars = CharArray(32)
            for (i in 0 until 16) {
                val b = digest[i].toInt() and 0xFF
                chars[i * 2] = HEX_CHARS[b ushr 4]
                chars[i * 2 + 1] = HEX_CHARS[b and 0x0F]
            }
            return String(chars)
        }
    }
}

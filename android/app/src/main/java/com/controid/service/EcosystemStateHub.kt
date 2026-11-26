package com.controid.service

import android.net.Uri
import androidx.compose.ui.graphics.ImageBitmap
import com.controid.clipboard.ClipboardEntry
import com.controid.dock.DockLaunchFeedback
import com.controid.dock.DockSnapshotState
import com.controid.protocol.LinkStatus
import java.security.MessageDigest
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

enum class ShizukuState {
    UNAVAILABLE,
    PERMISSION_REQUIRED,
    READY,
    DAEMON_UNAVAILABLE
}

data class DiscoveredPcUi(
    val ip: String,
    val port: Int,
    val name: String,
    val pubkeyFp: String?
)

data class EcosystemSnapshot(
    val shizukuState: ShizukuState = ShizukuState.UNAVAILABLE,
    val bleActive: Boolean = false,
    val tetheringStatus: LinkStatus = LinkStatus.IDLE,
    val tcpConnected: Boolean = false,
    val hidConnected: Boolean = false,
    val hidFallbackActive: Boolean = false,
    val isStreaming: Boolean = false,
    val pairedKeyFingerprint: String? = null,
    val lastError: String? = null,
    val serviceRunning: Boolean = false,
    val shizukuInstalled: Boolean = false,
    val shizukuUid: Int? = null,
    val connectedClients: Int = 0,
    val hotspotSsid: String? = null,
    val hotspotBand5Ghz: Boolean = true,
    val tcpAuthenticated: Boolean = false,
    val tcpEncrypted: Boolean = false,
    val peerAddress: String? = null,
    val localLanIp: String? = null,
    val wifiConnected: Boolean = false,
    val discoveredPcs: List<DiscoveredPcUi> = emptyList(),
    val clipboardBackgroundGranted: Boolean = false,
    val streamWidth: Int = 0,
    val streamHeight: Int = 0,
    val streamFps: Int = 0,
    val streamBitrateMbps: Int = 0,
    val streamCodec: String = "H.264",
    val notificationAccessEnabled: Boolean = false,
    val findPhoneActive: Boolean = false,
    val fileTransferStatus: String? = null,
    val overlayPermissionGranted: Boolean = false
)

interface EcosystemCommands {
    fun requestShizukuPermission()
    fun startHotspot(prefer5Ghz: Boolean = true)
    fun stopHotspot()
    fun discoverAndConnectPc()
    fun clearPairing()
    fun sendClipboardNow()
    fun copyClipboardEntry(entry: ClipboardEntry)
    fun copyTextToClipboard(text: String)
    fun reconnectHid()
    fun sendMouseMove(dx: Int, dy: Int, wheel: Int = 0)
    fun sendMouseButtons(mask: Int)
    fun sendKey(modifiers: Int, hidUsage: Int, pressed: Boolean, linuxKeycode: Int? = null)
    fun sendConsumer(usage: Int)
    fun refreshDockApps(force: Boolean = false)
    fun launchDockApp(desktopId: String, action: String = "activate")
    fun setDockPinned(desktopId: String, pinned: Boolean)
    fun setDockPinnedOrder(pinnedIds: List<String>)
    fun sendDockSystemAction(action: String, value: String? = null)
    fun stopFindPhone()
    fun sendHandoffUrl(url: String, title: String? = null): Boolean
    fun refreshNotificationAccess()
    fun refreshOverlayPermission()
    fun sendSharedTextToClipboard(text: String)
    fun sendFileUris(uris: List<Uri>)
}

object EcosystemStateHub {
    private val _snapshot = MutableStateFlow(EcosystemSnapshot())
    val snapshot: StateFlow<EcosystemSnapshot> = _snapshot.asStateFlow()

    private val _clipboardHistory = MutableStateFlow<List<ClipboardEntry>>(emptyList())
    val clipboardHistory: StateFlow<List<ClipboardEntry>> = _clipboardHistory.asStateFlow()

    private val _dockSnapshot = MutableStateFlow(DockSnapshotState())
    val dockSnapshot: StateFlow<DockSnapshotState> = _dockSnapshot.asStateFlow()

    private val _dockIcons = MutableStateFlow<Map<String, ImageBitmap>>(emptyMap())
    val dockIcons: StateFlow<Map<String, ImageBitmap>> = _dockIcons.asStateFlow()

    private val _dockFeedback = MutableStateFlow<DockLaunchFeedback?>(null)
    val dockFeedback: StateFlow<DockLaunchFeedback?> = _dockFeedback.asStateFlow()

    private val _dockSpectrum = MutableStateFlow(List(16) { 0 })
    val dockSpectrum: StateFlow<List<Int>> = _dockSpectrum.asStateFlow()

    @Volatile
    private var commands: EcosystemCommands? = null

    fun registerCommands(handler: EcosystemCommands) {
        commands = handler
    }

    fun unregisterCommands(handler: EcosystemCommands) {
        if (commands === handler) {
            commands = null
        }
    }

    internal fun update(transform: (EcosystemSnapshot) -> EcosystemSnapshot) {
        _snapshot.update(transform)
    }

    internal fun updateClipboardHistory(entries: List<ClipboardEntry>) {
        _clipboardHistory.value = entries
    }

    internal fun updateDockSnapshot(transform: (DockSnapshotState) -> DockSnapshotState) {
        _dockSnapshot.update(transform)
    }

    internal fun updateDockIcons(icons: Map<String, ImageBitmap>) {
        _dockIcons.value = icons
    }

    internal fun emitDockFeedback(feedback: DockLaunchFeedback?) {
        _dockFeedback.value = feedback
    }

    internal fun updateDockSpectrum(bars: List<Int>) {
        _dockSpectrum.value = bars
    }

    fun setError(message: String?) {
        _snapshot.update { it.copy(lastError = message) }
    }

    fun requestShizukuPermission() {
        commands?.requestShizukuPermission()
            ?: setError("Service not running yet")
    }

    fun startHotspot(prefer5Ghz: Boolean = true) {
        commands?.startHotspot(prefer5Ghz)
            ?: setError("Service not running yet")
    }

    fun stopHotspot() {
        commands?.stopHotspot()
    }

    fun discoverAndConnectPc() {
        commands?.discoverAndConnectPc()
            ?: setError("Service not running yet")
    }

    fun clearPairing() {
        commands?.clearPairing()
    }

    fun sendClipboardNow() {
        commands?.sendClipboardNow()
            ?: setError("Service not running yet")
    }

    fun copyClipboardEntry(entry: ClipboardEntry) {
        commands?.copyClipboardEntry(entry)
    }

    fun copyTextToClipboard(text: String) {
        commands?.copyTextToClipboard(text)
    }

    fun reconnectHid() {
        commands?.reconnectHid()
    }

    fun sendMouseMove(dx: Int, dy: Int, wheel: Int = 0) {
        commands?.sendMouseMove(dx, dy, wheel)
    }

    fun sendMouseButtons(mask: Int) {
        commands?.sendMouseButtons(mask)
    }

    fun sendKey(modifiers: Int, hidUsage: Int, pressed: Boolean, linuxKeycode: Int? = null) {
        commands?.sendKey(modifiers, hidUsage, pressed, linuxKeycode)
    }

    fun sendConsumer(usage: Int) {
        commands?.sendConsumer(usage)
    }

    fun refreshDockApps(force: Boolean = false) {
        commands?.refreshDockApps(force)
    }

    fun launchDockApp(desktopId: String, action: String = "activate") {
        commands?.launchDockApp(desktopId, action)
    }

    fun setDockPinned(desktopId: String, pinned: Boolean) {
        commands?.setDockPinned(desktopId, pinned)
    }

    fun setDockPinnedOrder(pinnedIds: List<String>) {
        commands?.setDockPinnedOrder(pinnedIds)
    }

    fun sendDockSystemAction(action: String, value: String? = null) {
        commands?.sendDockSystemAction(action, value)
    }

    fun stopFindPhone() {
        commands?.stopFindPhone()
    }

    fun sendHandoffUrl(url: String, title: String? = null): Boolean {
        return commands?.sendHandoffUrl(url, title) ?: run {
            setError("Service not running yet")
            false
        }
    }

    fun refreshNotificationAccess() {
        commands?.refreshNotificationAccess()
    }

    fun refreshOverlayPermission() {
        commands?.refreshOverlayPermission()
    }

    fun sendSharedTextToClipboard(text: String) {
        commands?.sendSharedTextToClipboard(text)
            ?: setError("Service not running yet")
    }

    fun sendFileUris(uris: List<Uri>) {
        if (uris.isEmpty()) return
        commands?.sendFileUris(uris)
            ?: setError("Service not running yet")
    }

    fun formatPublicKeyFingerprint(pubkey: ByteArray): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(pubkey)
        return digest.take(16).joinToString(":") { b -> "%02X".format(b.toInt() and 0xFF) }
    }
}

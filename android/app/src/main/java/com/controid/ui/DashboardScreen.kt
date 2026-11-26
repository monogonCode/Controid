package com.controid.ui

import android.content.res.Configuration
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.AdminPanelSettings
import androidx.compose.material.icons.outlined.Bluetooth
import androidx.compose.material.icons.outlined.Cast
import androidx.compose.material.icons.outlined.ColorLens
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material.icons.outlined.Dashboard
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.Notifications
import androidx.compose.material.icons.outlined.NotificationsActive
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.UploadFile
import androidx.compose.material.icons.outlined.Wifi
import androidx.compose.material.icons.outlined.WifiTethering
import androidx.compose.material3.Icon
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.controid.continuity.sanitizeHandoffUrl
import com.controid.protocol.LinkStatus
import com.controid.service.EcosystemStateHub
import com.controid.service.ShizukuState
import com.controid.ui.dock.SekaiBannerPill
import com.controid.ui.dock.SekaiIconButton
import com.controid.ui.dock.SekaiKeyPill
import com.controid.ui.dock.SekaiMetricBox
import com.controid.ui.dock.SekaiPlate
import com.controid.ui.dock.SekaiResolvedTheme
import com.controid.ui.dock.SekaiSectionHeader
import com.controid.ui.dock.SekaiStatusBadge
import com.controid.ui.dock.SekaiTextInputPill

@Composable
fun DashboardScreen(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    onOpenTheme: () -> Unit,
    onRequestShizuku: () -> Unit,
    onStartHotspot: () -> Unit,
    onStopHotspot: () -> Unit,
    onClearPairing: () -> Unit,
    onDiscoverAndConnectPc: () -> Unit,
    onOpenNotificationSettings: () -> Unit,
    onOpenOverlayPermissionSettings: () -> Unit,
    onSendHandoffUrl: (String) -> Boolean,
    onStopFindPhone: () -> Unit,
    onSendFileUris: (List<Uri>) -> Unit,
    modifier: Modifier = Modifier
) {
    val configuration = LocalConfiguration.current
    val scrollState = rememberScrollState()
    val hubSnapshot by EcosystemStateHub.snapshot.collectAsState()
    val isTcpEncrypted = state.tcpEncrypted || (state.tcpAuthenticated && hubSnapshot.tcpEncrypted)

    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        val isLandscape = configuration.orientation == Configuration.ORIENTATION_LANDSCAPE ||
            maxWidth > maxHeight
        val wideLayout = isLandscape || maxWidth >= 560.dp

        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(scrollState)
                .padding(
                    horizontal = if (isLandscape) 12.dp else 14.dp,
                    vertical = if (isLandscape) 8.dp else 10.dp
                ),
            verticalArrangement = Arrangement.spacedBy(if (isLandscape) 8.dp else 10.dp)
        ) {
            // Compact SekaiPop Header
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween
            ) {
                val linkModeText = when {
                    state.hotspotActive -> "Hotspot 5 GHz"
                    state.wifiConnected || !state.localLanIp.isNullOrBlank() -> "Wi-Fi LAN"
                    else -> "En espera"
                }
                val bannerSubtitle = when {
                    state.tcpAuthenticated -> "$linkModeText • ${state.peerAddress ?: "PC activo"}"
                    state.hotspotActive -> "Hotspot 5 GHz • ${state.hotspotSsid ?: "esperando PC"}"
                    !state.localLanIp.isNullOrBlank() -> "LAN: ${state.localLanIp}:55777"
                    else -> "Sin Wi-Fi LAN • :55777"
                }
                SekaiBannerPill(
                    theme = theme,
                    title = "Panel Controid",
                    subtitle = bannerSubtitle,
                    icon = Icons.Outlined.Dashboard,
                    modifier = Modifier.weight(1f, fill = false)
                )

                Spacer(Modifier.width(8.dp))

                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    SekaiStatusBadge(
                        theme = theme,
                        text = when {
                            state.tcpAuthenticated && isTcpEncrypted -> "Conectado • E2E"
                            state.tcpAuthenticated -> "Conectado"
                            else -> "Desconectado"
                        },
                        dotColor = if (state.tcpAuthenticated) theme.accentB else theme.pinkAccent
                    )
                    SekaiIconButton(
                        theme = theme,
                        icon = Icons.Outlined.ColorLens,
                        contentDescription = "Estética SekaiPop",
                        size = 36.dp,
                        onClick = onOpenTheme
                    )
                }
            }

            if (!state.statusDetail.isNullOrBlank()) {
                SekaiPlate(
                    theme = theme,
                    cornerRadius = 16.dp,
                    shadowOffset = 3.dp,
                    fillColor = theme.pinkAccent.copy(alpha = 0.25f),
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text(
                        text = state.statusDetail,
                        color = theme.ink,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Bold,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp)
                    )
                }
            }

            if (state.findPhoneActive) {
                FindPhoneAlertBanner(
                    theme = theme,
                    onStopFindPhone = onStopFindPhone,
                    modifier = Modifier.fillMaxWidth()
                )
            }

            LanDiscoveryCard(
                state = state,
                theme = theme,
                compact = isLandscape,
                onDiscoverAndConnectPc = onDiscoverAndConnectPc,
                modifier = Modifier.fillMaxWidth()
            )

            ContinuityCard(
                state = state,
                theme = theme,
                compact = isLandscape,
                onOpenNotificationSettings = onOpenNotificationSettings,
                onSendHandoffUrl = onSendHandoffUrl,
                onStopFindPhone = onStopFindPhone,
                onSendFileUris = onSendFileUris,
                modifier = Modifier.fillMaxWidth()
            )

            if (wideLayout) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    ShizukuCard(
                        state = state,
                        theme = theme,
                        compact = true,
                        onRequestShizuku = onRequestShizuku,
                        modifier = Modifier.weight(1f)
                    )
                    HotspotBleCard(
                        state = state,
                        theme = theme,
                        compact = true,
                        onStartHotspot = onStartHotspot,
                        onStopHotspot = onStopHotspot,
                        modifier = Modifier.weight(1f)
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    TcpPairingCard(
                        state = state,
                        theme = theme,
                        compact = true,
                        isEncrypted = isTcpEncrypted,
                        onClearPairing = onClearPairing,
                        modifier = Modifier.weight(1f)
                    )
                    ScreenStreamCard(
                        state = state,
                        theme = theme,
                        compact = true,
                        onOpenOverlayPermissionSettings = onOpenOverlayPermissionSettings,
                        modifier = Modifier.weight(1f)
                    )
                }
            } else {
                ShizukuCard(
                    state = state,
                    theme = theme,
                    compact = false,
                    onRequestShizuku = onRequestShizuku,
                    modifier = Modifier.fillMaxWidth()
                )
                HotspotBleCard(
                    state = state,
                    theme = theme,
                    compact = false,
                    onStartHotspot = onStartHotspot,
                    onStopHotspot = onStopHotspot,
                    modifier = Modifier.fillMaxWidth()
                )
                TcpPairingCard(
                    state = state,
                    theme = theme,
                    compact = false,
                    isEncrypted = isTcpEncrypted,
                    onClearPairing = onClearPairing,
                    modifier = Modifier.fillMaxWidth()
                )
                ScreenStreamCard(
                    state = state,
                    theme = theme,
                    compact = false,
                    onOpenOverlayPermissionSettings = onOpenOverlayPermissionSettings,
                    modifier = Modifier.fillMaxWidth()
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun LanDiscoveryCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    onDiscoverAndConnectPc: () -> Unit,
    modifier: Modifier = Modifier
) {
    val hasLanIp = !state.localLanIp.isNullOrBlank()
    val linkModeLabel = if (state.hotspotActive) "Hotspot 5 GHz" else "Wi-Fi LAN"
    val badgeText = when {
        state.hotspotActive -> "Hotspot 5 GHz"
        state.wifiConnected || hasLanIp -> "Wi-Fi LAN"
        else -> "Sin Wi-Fi LAN"
    }
    val badgeColor = when {
        state.tcpAuthenticated -> theme.accentB
        state.hotspotActive || state.wifiConnected || hasLanIp -> theme.accentA
        else -> theme.pinkAccent
    }

    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.Wifi,
                title = "Descubrimiento LAN",
                accentColor = theme.accentB,
                badgeText = badgeText,
                badgeColor = badgeColor
            )

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                SekaiStatusBadge(
                    theme = theme,
                    text = if (hasLanIp) "LAN: ${state.localLanIp}:55777" else "Sin Wi-Fi LAN",
                    dotColor = if (hasLanIp) theme.accentB else theme.pinkAccent
                )
                SekaiStatusBadge(
                    theme = theme,
                    text = "Enlace: $linkModeLabel",
                    dotColor = if (state.hotspotActive) theme.accentA else theme.accentB
                )
            }

            if (state.discoveredPcs.isNotEmpty()) {
                Text(
                    text = "PCs detectados en LAN",
                    color = theme.inkSub,
                    fontSize = 10.5.sp,
                    fontWeight = FontWeight.Bold
                )
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    state.discoveredPcs.forEach { pc ->
                        val isActivePeer = state.tcpAuthenticated && state.peerAddress == pc.ip
                        Row(
                            modifier = Modifier
                                .clip(RoundedCornerShape(12.dp))
                                .background(if (isActivePeer) theme.accentB.copy(alpha = 0.25f) else theme.surfaceHover)
                                .border(
                                    width = 1.6.dp,
                                    color = if (isActivePeer) theme.accentB else theme.line.copy(alpha = 0.7f),
                                    shape = RoundedCornerShape(12.dp)
                                )
                                .clickable(onClick = onDiscoverAndConnectPc)
                                .padding(horizontal = 10.dp, vertical = 6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp)
                        ) {
                            Icon(
                                imageVector = Icons.Outlined.Computer,
                                contentDescription = null,
                                tint = theme.ink,
                                modifier = Modifier.size(15.dp)
                            )
                            Column {
                                Text(
                                    text = pc.name,
                                    color = theme.ink,
                                    fontSize = 11.5.sp,
                                    fontWeight = FontWeight.ExtraBold,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                                Text(
                                    text = buildString {
                                        append("${pc.ip}:${pc.port}")
                                        if (!pc.pubkeyFp.isNullOrBlank()) {
                                            append(" • ${pc.pubkeyFp.take(8)}")
                                        }
                                    },
                                    color = theme.inkSub,
                                    fontSize = 10.sp,
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.Bold,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                            }
                        }
                    }
                }
            } else {
                Text(
                    text = "Anuncio automático UDP :55778 para enlazar sin activar hotspot.",
                    color = theme.inkSub,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.End,
                verticalAlignment = Alignment.CenterVertically
            ) {
                SekaiKeyPill(
                    theme = theme,
                    active = true,
                    fillColor = theme.accentA,
                    shadowOffset = 2.5.dp,
                    onClick = onDiscoverAndConnectPc
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.Search,
                            contentDescription = null,
                            tint = Color(0xFF1A1110),
                            modifier = Modifier.size(15.dp)
                        )
                        Text(
                            text = "Buscar / Conectar PC",
                            color = Color(0xFF1A1110),
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Black
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ShizukuCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    onRequestShizuku: () -> Unit,
    modifier: Modifier = Modifier
) {
    var showGuide by rememberSaveable { mutableStateOf(false) }

    val statusLabel = when (state.shizukuState) {
        ShizukuState.READY -> "UID ${state.shizukuUid ?: 2000} OK"
        ShizukuState.PERMISSION_REQUIRED -> "Permiso"
        ShizukuState.DAEMON_UNAVAILABLE -> "Daemon Lost"
        ShizukuState.UNAVAILABLE -> if (state.shizukuInstalled) "Detenido" else "Offline"
    }
    val statusColor = when (state.shizukuState) {
        ShizukuState.READY -> theme.accentB
        ShizukuState.PERMISSION_REQUIRED -> theme.accentA
        ShizukuState.DAEMON_UNAVAILABLE, ShizukuState.UNAVAILABLE -> theme.pinkAccent
    }

    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.AdminPanelSettings,
                title = "Shizuku Bridge",
                accentColor = theme.accentB,
                badgeText = statusLabel,
                badgeColor = statusColor
            )

            Text(
                text = "VirtualDisplay UID 2000, hotspot 5 GHz y portapapeles en segundo plano.",
                color = theme.inkSub,
                fontSize = 11.5.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = if (compact) 2 else 3,
                overflow = TextOverflow.Ellipsis
            )

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                SekaiKeyPill(
                    theme = theme,
                    active = !state.shizukuGranted,
                    fillColor = if (state.shizukuGranted) theme.surfaceHover else theme.accentA,
                    shadowOffset = 2.5.dp,
                    onClick = { if (!state.shizukuGranted) onRequestShizuku() }
                ) {
                    Text(
                        text = if (state.shizukuGranted) "Autorizado" else "Dar permiso",
                        color = if (state.shizukuGranted) theme.inkSub else Color(0xFF1A1110),
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Black
                    )
                }

                Row(
                    modifier = Modifier
                        .clip(RoundedCornerShape(999.dp))
                        .clickable { showGuide = !showGuide }
                        .padding(horizontal = 8.dp, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp)
                ) {
                    Text(
                        text = if (showGuide) "Ocultar guía" else "Guía",
                        color = theme.ink,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.ExtraBold
                    )
                    Icon(
                        imageVector = if (showGuide) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore,
                        contentDescription = null,
                        tint = theme.ink,
                        modifier = Modifier.size(16.dp)
                    )
                }
            }

            AnimatedVisibility(visible = showGuide) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(12.dp))
                        .background(theme.surfaceHover)
                        .border(1.6.dp, theme.line.copy(alpha = 0.6f), RoundedCornerShape(12.dp))
                        .padding(10.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp)
                ) {
                    Text(
                        text = "Reconexión Shizuku",
                        color = theme.ink,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Black
                    )
                    Text(
                        text = "1. Abre Shizuku e inicia por Depuración inalámbrica o ADB.",
                        color = theme.inkSub,
                        fontSize = 11.sp
                    )
                    Text(
                        text = "2. Verifica UID 2000 (shell) y pulsa 'Dar permiso'.",
                        color = theme.inkSub,
                        fontSize = 11.sp
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun HotspotBleCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    onStartHotspot: () -> Unit,
    onStopHotspot: () -> Unit,
    modifier: Modifier = Modifier
) {
    val isActive = state.hotspotActive || state.linkStatus == LinkStatus.ACTIVE
    val isBusy = state.linkStatus == LinkStatus.STARTING
    val statusColor = when (state.linkStatus) {
        LinkStatus.ACTIVE -> theme.accentB
        LinkStatus.STARTING -> theme.accentA
        LinkStatus.IDLE -> theme.inkSub
        else -> theme.pinkAccent
    }

    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.WifiTethering,
                title = "BLE & Hotspot 5 GHz",
                accentColor = theme.accentA,
                badgeText = state.linkStatus.name,
                badgeColor = statusColor
            )

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                SekaiStatusBadge(
                    theme = theme,
                    text = if (state.hotspotBand5Ghz) "5 GHz" else "2.4 GHz",
                    dotColor = theme.accentB
                )
                SekaiStatusBadge(
                    theme = theme,
                    text = if (state.bleAdvertising) "BLE GATT Ready" else "BLE Idle",
                    dotColor = if (state.bleAdvertising) theme.accentA else theme.inkSub
                )
                if (state.connectedClients > 0) {
                    SekaiStatusBadge(
                        theme = theme,
                        text = "${state.connectedClients} cliente(s)",
                        dotColor = theme.pinkAccent
                    )
                }
            }

            if (!state.hotspotSsid.isNullOrBlank()) {
                Text(
                    text = "SSID: ${state.hotspotSsid}",
                    color = theme.ink,
                    fontSize = 11.5.sp,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = if (isActive) "Hotspot activo" else "Hotspot en espera",
                        color = theme.ink,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.ExtraBold
                    )
                    Text(
                        text = "Respaldo opcional sin router Wi-Fi (5 GHz evita interferencias con BLE HID)",
                        color = theme.inkSub,
                        fontSize = 11.sp,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis
                    )
                }
                Switch(
                    checked = isActive || isBusy,
                    onCheckedChange = { enable ->
                        if (enable) onStartHotspot() else onStopHotspot()
                    }
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TcpPairingCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    isEncrypted: Boolean,
    onClearPairing: () -> Unit,
    modifier: Modifier = Modifier
) {
    val statusText = when {
        state.tcpAuthenticated && isEncrypted -> "Autenticado • E2E"
        state.tcpAuthenticated -> "Autenticado"
        state.tcpConnected -> "Handshake"
        else -> "Puerto :55777"
    }
    val statusColor = when {
        state.tcpAuthenticated -> theme.accentB
        state.tcpConnected -> theme.accentA
        else -> theme.inkSub
    }

    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.Key,
                title = "Vínculo Ed25519",
                accentColor = theme.pinkAccent,
                badgeText = statusText,
                badgeColor = statusColor
            )

            if (state.tcpAuthenticated && isEncrypted) {
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    SekaiStatusBadge(
                        theme = theme,
                        text = "E2E • ECDH P-256 + AES-256-GCM",
                        dotColor = theme.accentB,
                        fillColor = theme.accentB.copy(alpha = 0.18f)
                    )
                }
            }

            if (!state.peerAddress.isNullOrBlank()) {
                Text(
                    text = "Peer: ${state.peerAddress}",
                    color = theme.ink,
                    fontSize = 11.5.sp,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold
                )
            }

            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(12.dp))
                    .background(theme.surfaceHover)
                    .border(1.6.dp, theme.line.copy(alpha = 0.6f), RoundedCornerShape(12.dp))
                    .padding(horizontal = 10.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(2.dp)
            ) {
                Text(
                    text = "Huella emparejada",
                    color = theme.inkSub,
                    fontSize = 10.5.sp,
                    fontWeight = FontWeight.Bold
                )
                Text(
                    text = state.pairedFingerprint ?: "Sin peer (Trust-On-First-Use activo)",
                    color = theme.ink,
                    fontSize = 11.5.sp,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.End
            ) {
                val canRevoke = state.isPaired || !state.pairedFingerprint.isNullOrBlank()
                SekaiKeyPill(
                    theme = theme,
                    fillColor = if (canRevoke) theme.pinkAccent.copy(alpha = 0.85f) else theme.surfaceHover,
                    shadowOffset = 2.5.dp,
                    onClick = { if (canRevoke) onClearPairing() }
                ) {
                    Text(
                        text = "Revocar vínculo",
                        color = if (canRevoke) Color(0xFF1A1110) else theme.inkSub,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Black
                    )
                }
            }
        }
    }
}

@Composable
private fun ScreenStreamCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    onOpenOverlayPermissionSettings: () -> Unit,
    modifier: Modifier = Modifier
) {
    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.Cast,
                title = "Live Screen Stream",
                accentColor = theme.accentB,
                badgeText = if (state.streamActive) "Streaming" else "En espera",
                badgeColor = if (state.streamActive) theme.accentB else theme.inkSub
            )

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                SekaiStatusBadge(
                    theme = theme,
                    text = if (state.overlayPermissionGranted) {
                        "Puntero visible"
                    } else {
                        "Sin permiso de puntero"
                    },
                    dotColor = if (state.overlayPermissionGranted) theme.accentB else theme.pinkAccent
                )

                if (!state.overlayPermissionGranted) {
                    Spacer(Modifier.width(8.dp))
                    SekaiKeyPill(
                        theme = theme,
                        active = true,
                        fillColor = theme.accentA,
                        shadowOffset = 2.5.dp,
                        onClick = onOpenOverlayPermissionSettings
                    ) {
                        Text(
                            text = "Activar puntero",
                            color = Color(0xFF1A1110),
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.Black
                        )
                    }
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                SekaiMetricBox(
                    theme = theme,
                    label = "Códec",
                    value = state.streamCodec.uppercase(),
                    modifier = Modifier.weight(1f)
                )
                SekaiMetricBox(
                    theme = theme,
                    label = "Resolución",
                    value = if (state.streamWidth > 0 && state.streamHeight > 0) {
                        "${state.streamWidth}x${state.streamHeight}"
                    } else {
                        "Auto"
                    },
                    modifier = Modifier.weight(1f)
                )
                SekaiMetricBox(
                    theme = theme,
                    label = "Tasa",
                    value = if (state.streamFps > 0) {
                        "${state.streamFps}fps/${state.streamBitrateMbps}M"
                    } else {
                        "Demanda"
                    },
                    modifier = Modifier.weight(1f)
                )
            }

            Text(
                text = "SurfaceControl + MediaCodec Annex-B zero-copy con watchdog de heartbeat de 5 s.",
                color = theme.inkSub,
                fontSize = 11.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis
            )
        }
    }
}

@Composable
private fun FindPhoneAlertBanner(
    theme: SekaiResolvedTheme,
    onStopFindPhone: () -> Unit,
    modifier: Modifier = Modifier
) {
    SekaiPlate(
        theme = theme,
        cornerRadius = 18.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.pinkAccent.copy(alpha = 0.25f),
        modifier = modifier
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            Row(
                modifier = Modifier.weight(1f),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Icon(
                    imageVector = Icons.Outlined.NotificationsActive,
                    contentDescription = null,
                    tint = theme.ink,
                    modifier = Modifier.size(20.dp)
                )
                Column {
                    Text(
                        text = "Buscar teléfono sonando",
                        color = theme.ink,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Black
                    )
                    Text(
                        text = "Alarma activada desde tu PC Linux",
                        color = theme.inkSub,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold
                    )
                }
            }
            Spacer(Modifier.width(8.dp))
            SekaiKeyPill(
                theme = theme,
                fillColor = theme.pinkAccent,
                shadowOffset = 2.5.dp,
                onClick = onStopFindPhone
            ) {
                Text(
                    text = "Detener timbre",
                    color = Color(0xFF1A1110),
                    fontSize = 12.sp,
                    fontWeight = FontWeight.Black
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ContinuityCard(
    state: EcosystemUiState,
    theme: SekaiResolvedTheme,
    compact: Boolean,
    onOpenNotificationSettings: () -> Unit,
    onSendHandoffUrl: (String) -> Boolean,
    onStopFindPhone: () -> Unit,
    onSendFileUris: (List<Uri>) -> Unit,
    modifier: Modifier = Modifier
) {
    var handoffInput by rememberSaveable { mutableStateOf("") }
    var handoffFeedback by remember { mutableStateOf<String?>(null) }
    val filePickerLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenMultipleDocuments()
    ) { uris ->
        if (uris.isNotEmpty()) {
            onSendFileUris(uris)
        }
    }

    val submitHandoff: () -> Unit = {
        val trimmed = handoffInput.trim()
        when {
            trimmed.isEmpty() -> {
                handoffFeedback = "Introduce un enlace válido"
            }
            sanitizeHandoffUrl(trimmed) == null -> {
                handoffFeedback = "URL inválida (usa http, https, mailto, tel o geo)"
            }
            !state.tcpAuthenticated -> {
                handoffFeedback = "Conecta primero con tu PC"
            }
            onSendHandoffUrl(trimmed) -> {
                handoffInput = ""
                handoffFeedback = "Enlace enviado al PC"
            }
            else -> {
                handoffFeedback = "No se pudo enviar el enlace"
            }
        }
    }

    SekaiPlate(
        theme = theme,
        cornerRadius = 20.dp,
        shadowOffset = 3.5.dp,
        fillColor = theme.surface,
        modifier = modifier
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 7.dp else 9.dp)
        ) {
            SekaiSectionHeader(
                theme = theme,
                icon = Icons.Outlined.Notifications,
                title = "Continuidad",
                accentColor = theme.accentA,
                badgeText = if (state.notificationAccessEnabled) "Notif. Activas" else "Sin permiso",
                badgeColor = if (state.notificationAccessEnabled) theme.accentB else theme.pinkAccent
            )

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                SekaiStatusBadge(
                    theme = theme,
                    text = if (state.notificationAccessEnabled) {
                        "Acceso a notificaciones"
                    } else {
                        "Permiso requerido"
                    },
                    dotColor = if (state.notificationAccessEnabled) theme.accentB else theme.pinkAccent
                )
                if (state.findPhoneActive) {
                    SekaiStatusBadge(
                        theme = theme,
                        text = "Timbre activo",
                        dotColor = theme.pinkAccent
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = "Espejo de notificaciones, controles multimedia y Handoff.",
                    color = theme.inkSub,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f)
                )
                Spacer(Modifier.width(8.dp))
                SekaiKeyPill(
                    theme = theme,
                    active = !state.notificationAccessEnabled,
                    fillColor = if (state.notificationAccessEnabled) theme.surfaceHover else theme.accentA,
                    shadowOffset = 2.5.dp,
                    onClick = onOpenNotificationSettings
                ) {
                    Text(
                        text = if (state.notificationAccessEnabled) "Ajustes notif." else "Dar acceso",
                        color = if (state.notificationAccessEnabled) theme.ink else Color(0xFF1A1110),
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Black
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                SekaiTextInputPill(
                    theme = theme,
                    value = handoffInput,
                    onValueChange = {
                        handoffInput = it
                        handoffFeedback = null
                    },
                    placeholder = "https://… enviar enlace a PC",
                    compact = compact,
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Uri,
                        imeAction = ImeAction.Send
                    ),
                    keyboardActions = KeyboardActions(onSend = { submitHandoff() }),
                    modifier = Modifier.weight(1f)
                )

                val canSend = handoffInput.isNotBlank() && state.tcpAuthenticated
                SekaiKeyPill(
                    theme = theme,
                    active = canSend,
                    fillColor = if (canSend) theme.accentB else theme.surfaceHover,
                    shadowOffset = 2.5.dp,
                    onClick = submitHandoff
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp)
                    ) {
                        Icon(
                            imageVector = Icons.AutoMirrored.Outlined.Send,
                            contentDescription = null,
                            tint = if (canSend) Color(0xFF1A1110) else theme.inkSub,
                            modifier = Modifier.size(14.dp)
                        )
                        Text(
                            text = "Enviar a PC",
                            color = if (canSend) Color(0xFF1A1110) else theme.inkSub,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Black
                        )
                    }
                }
            }

            if (!handoffFeedback.isNullOrBlank()) {
                Text(
                    text = handoffFeedback.orEmpty(),
                    color = theme.inkSub,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.Bold
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = "File Drop bidireccional hacia Descargas/Controid.",
                    color = theme.inkSub,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f)
                )
                Spacer(Modifier.width(8.dp))
                SekaiKeyPill(
                    theme = theme,
                    active = state.tcpAuthenticated,
                    fillColor = if (state.tcpAuthenticated) theme.accentA else theme.surfaceHover,
                    shadowOffset = 2.5.dp,
                    onClick = { filePickerLauncher.launch(arrayOf("*/*")) }
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp)
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.UploadFile,
                            contentDescription = null,
                            tint = if (state.tcpAuthenticated) Color(0xFF1A1110) else theme.inkSub,
                            modifier = Modifier.size(14.dp)
                        )
                        Text(
                            text = "Enviar archivo al PC",
                            color = if (state.tcpAuthenticated) Color(0xFF1A1110) else theme.inkSub,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Black
                        )
                    }
                }
            }

            if (!state.fileTransferStatus.isNullOrBlank()) {
                Text(
                    text = state.fileTransferStatus,
                    color = theme.ink,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.Bold,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis
                )
            }

            if (state.findPhoneActive) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.End
                ) {
                    SekaiKeyPill(
                        theme = theme,
                        fillColor = theme.pinkAccent,
                        shadowOffset = 2.5.dp,
                        onClick = onStopFindPhone
                    ) {
                        Text(
                            text = "Silenciar alarma",
                            color = Color(0xFF1A1110),
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Black
                        )
                    }
                }
            }
        }
    }
}

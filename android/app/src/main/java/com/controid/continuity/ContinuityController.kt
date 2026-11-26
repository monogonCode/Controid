package com.controid.continuity

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.Ringtone
import android.media.RingtoneManager
import android.net.Uri
import android.util.Log
import androidx.core.app.NotificationCompat
import com.controid.MainActivity
import com.controid.R
import com.controid.protocol.Frame
import com.controid.protocol.Multiplexer
import com.controid.protocol.ProtocolConstants
import com.controid.service.EcosystemForegroundService
import com.controid.service.EcosystemStateHub
import java.io.ByteArrayOutputStream
import java.nio.charset.StandardCharsets
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

class ContinuityController(
    private val context: Context,
    private val scope: CoroutineScope,
    private val multiplexerProvider: () -> Multiplexer?
) {
    private val inboundStreams = ConcurrentHashMap<Int, ByteArrayOutputStream>()
    private val nextStreamId = AtomicInteger(STREAM_ID_MIN)
    private val handoffNotifCounter = AtomicInteger(HANDOFF_NOTIFICATION_BASE_ID)
    private val sendMutex = Mutex()

    @OptIn(ExperimentalCoroutinesApi::class)
    private val serialSendDispatcher = Dispatchers.IO.limitedParallelism(1)

    private val findPhoneLock = Any()
    @Volatile
    private var findPhoneActive = false
    private var activeRingtone: Ringtone? = null
    private var findPhoneTimeoutJob: Job? = null

    private val bridgeListener = object : NotificationListenerBridge.Listener {
        override fun onPosted(payload: MirroredNotificationPayload) {
            val mux = multiplexerProvider() ?: return
            sendContinuityJson(mux, ProtocolConstants.CONT_NOTIF_POSTED, payload.toJsonString())
        }

        override fun onRemoved(key: String) {
            val mux = multiplexerProvider() ?: return
            sendContinuityJson(
                mux,
                ProtocolConstants.CONT_NOTIF_REMOVED,
                ContinuityJson.notificationRemoved(key)
            )
        }

        override fun onSnapshot(notifications: List<MirroredNotificationPayload>) {
            val mux = multiplexerProvider() ?: return
            sendSnapshotBounded(mux, notifications)
        }

        override fun onMediaStateChanged(state: PhoneMediaStatePayload) {
            val mux = multiplexerProvider() ?: return
            sendContinuityJson(mux, ProtocolConstants.CONT_PHONE_MEDIA_STATE, state.toJsonString())
        }

        override fun onServiceConnectedChanged(connected: Boolean) {
            val enabled = connected || NotificationListenerBridge.isNotificationAccessEnabled(context)
            EcosystemStateHub.update { it.copy(notificationAccessEnabled = enabled) }
            if (connected) {
                multiplexerProvider()?.let { mux ->
                    pushFullSync(mux)
                }
            }
        }
    }

    fun start() {
        NotificationListenerBridge.setListener(bridgeListener)
        refreshNotificationAccess()
    }

    fun stop() {
        NotificationListenerBridge.setListener(null)
        stopFindPhone()
        inboundStreams.clear()
    }

    fun refreshNotificationAccess() {
        val enabled = NotificationListenerBridge.isConnected() ||
            NotificationListenerBridge.isNotificationAccessEnabled(context)
        EcosystemStateHub.update { it.copy(notificationAccessEnabled = enabled) }
    }

    fun onTcpConnected(mux: Multiplexer) {
        NotificationListenerBridge.setListener(bridgeListener)
        refreshNotificationAccess()
        pushFullSync(mux)
    }

    suspend fun handleIncomingFrame(frame: Frame, multiplexer: Multiplexer) {
        try {
            if (frame.channelId != ProtocolConstants.CHANNEL_CONTINUITY) return
            val sid = frame.streamId.toInt() and 0xFFFF
            val flags = frame.flags.toInt()
            val isStart = (flags and ProtocolConstants.FLAG_START.toInt()) != 0
            val isEnd = (flags and ProtocolConstants.FLAG_END.toInt()) != 0
            val isAbort = (flags and ProtocolConstants.FLAG_ABORT.toInt()) != 0

            if (isAbort) {
                inboundStreams.remove(sid)
                return
            }

            val payloadBytes: ByteArray? = when {
                isStart && isEnd -> {
                    inboundStreams.remove(sid)
                    frame.payload.copyOf(frame.payloadLength)
                }

                isStart -> {
                    if (frame.payloadLength > MAX_CONTINUITY_MSG_BYTES) {
                        inboundStreams.remove(sid)
                        null
                    } else {
                        val baos = ByteArrayOutputStream(frame.payloadLength.coerceAtLeast(512))
                        if (frame.payloadLength > 0) {
                            baos.write(frame.payload, 0, frame.payloadLength)
                        }
                        inboundStreams[sid] = baos
                        null
                    }
                }

                else -> {
                    val baos = inboundStreams[sid] ?: return
                    if (baos.size() + frame.payloadLength > MAX_CONTINUITY_MSG_BYTES) {
                        inboundStreams.remove(sid)
                        null
                    } else {
                        if (frame.payloadLength > 0) {
                            baos.write(frame.payload, 0, frame.payloadLength)
                        }
                        if (isEnd) {
                            inboundStreams.remove(sid)
                            baos.toByteArray()
                        } else {
                            null
                        }
                    }
                }
            }

            if (payloadBytes != null && payloadBytes.isNotEmpty()) {
                processMessage(payloadBytes, multiplexer)
            }
        } finally {
            multiplexer.recycle(frame)
        }
    }

    fun abortStream(streamId: Int) {
        inboundStreams.remove(streamId and 0xFFFF)
    }

    fun reset() {
        inboundStreams.clear()
    }

    fun sendHandoffUrl(url: String, title: String? = null): Boolean {
        val sanitized = sanitizeHandoffUrl(url.trim()) ?: return false
        val mux = multiplexerProvider() ?: return false
        val cleanTitle = title?.trim()?.takeIf { it.isNotBlank() }
        val json = HandoffUrlPayload(url = sanitized, title = cleanTitle).toJsonString()
        sendContinuityJson(mux, ProtocolConstants.CONT_HANDOFF_FROM_PHONE, json)
        return true
    }

    fun stopFindPhone() {
        val wasActive: Boolean
        synchronized(findPhoneLock) {
            findPhoneTimeoutJob?.cancel()
            findPhoneTimeoutJob = null
            runCatching { activeRingtone?.stop() }
            activeRingtone = null
            wasActive = findPhoneActive
            findPhoneActive = false
        }

        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        runCatching { nm?.cancel(FIND_PHONE_NOTIFICATION_ID) }

        EcosystemStateHub.update { it.copy(findPhoneActive = false) }
        if (wasActive) {
            multiplexerProvider()?.let { mux ->
                sendContinuityJson(
                    mux,
                    ProtocolConstants.CONT_FIND_PHONE_STATE,
                    ContinuityJson.findPhoneState(false)
                )
            }
        }
    }

    private fun pushFullSync(mux: Multiplexer) {
        val notifications = NotificationListenerBridge.snapshotActiveNotifications()
        sendSnapshotBounded(mux, notifications)
        val mediaState = NotificationListenerBridge.currentMediaState(context)
        sendContinuityJson(mux, ProtocolConstants.CONT_PHONE_MEDIA_STATE, mediaState.toJsonString())
        sendContinuityJson(
            mux,
            ProtocolConstants.CONT_FIND_PHONE_STATE,
            ContinuityJson.findPhoneState(findPhoneActive)
        )
    }

    private fun processMessage(payload: ByteArray, multiplexer: Multiplexer) {
        val opcode = payload[0]
        val json = if (payload.size > 1) {
            String(payload, 1, payload.size - 1, StandardCharsets.UTF_8)
        } else {
            "{}"
        }

        when (opcode) {
            ProtocolConstants.CONT_NOTIF_DISMISS -> {
                val key = ContinuityJson.parseKeyOnly(json) ?: return
                NotificationListenerBridge.dismissNotification(key)
            }

            ProtocolConstants.CONT_NOTIF_REPLY -> {
                val (key, text) = ContinuityJson.parseReplyCommand(json) ?: return
                NotificationListenerBridge.replyToNotification(key, text)
            }

            ProtocolConstants.CONT_NOTIF_ACTION -> {
                val (key, actionId) = ContinuityJson.parseActionCommand(json) ?: return
                NotificationListenerBridge.triggerNotificationAction(key, actionId)
            }

            ProtocolConstants.CONT_NOTIF_SYNC_REQ -> {
                pushFullSync(multiplexer)
            }

            ProtocolConstants.CONT_HANDOFF_TO_PHONE -> {
                handleHandoffToPhone(json)
            }

            ProtocolConstants.CONT_FIND_PHONE -> {
                val (active, durationSecs) = ContinuityJson.parseFindPhoneCommand(json) ?: return
                if (active) {
                    startFindPhone(durationSecs)
                } else {
                    stopFindPhone()
                }
            }

            ProtocolConstants.CONT_PHONE_MEDIA_CONTROL -> {
                val action = ContinuityJson.parseMediaControlAction(json) ?: return
                val updated = NotificationListenerBridge.controlMedia(context, action)
                sendContinuityJson(
                    multiplexer,
                    ProtocolConstants.CONT_PHONE_MEDIA_STATE,
                    updated.toJsonString()
                )
            }
        }
    }

    private fun handleHandoffToPhone(json: String) {
        val payload = HandoffUrlPayload.fromJson(json) ?: return
        val sanitizedUrl = sanitizeHandoffUrl(payload.url) ?: run {
            Log.w(TAG, "Rejected unsafe handoff URL")
            return
        }

        val viewIntent = Intent(Intent.ACTION_VIEW, Uri.parse(sanitizedUrl)).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }

        ensureHandoffChannel()
        val notifId = handoffNotifCounter.incrementAndGet()
        val pendingIntent = PendingIntent.getActivity(
            context,
            notifId,
            viewIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val title = payload.title?.takeIf { it.isNotBlank() } ?: "Enlace enviado desde PC"
        val notification = NotificationCompat.Builder(context, CHANNEL_HANDOFF_ID)
            .setSmallIcon(R.drawable.ic_stat_controid)
            .setContentTitle(title)
            .setContentText(sanitizedUrl)
            .setStyle(NotificationCompat.BigTextStyle().bigText(sanitizedUrl))
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setCategory(NotificationCompat.CATEGORY_RECOMMENDATION)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .addAction(R.drawable.ic_stat_controid, "Abrir", pendingIntent)
            .build()

        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        runCatching { nm?.notify(notifId, notification) }

        // Best-effort direct open when foregrounded / permitted; Android 10+ BAL restrictions
        // may suppress background launches, leaving the high-priority notification clickable.
        runCatching { context.startActivity(viewIntent) }
    }

    private fun startFindPhone(durationSecs: Int) {
        val clampedSecs = durationSecs.coerceIn(MIN_FIND_PHONE_SECS, MAX_FIND_PHONE_SECS)
        val alarmAttrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_ALARM)
            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
            .build()

        val ringtone = resolveAlarmRingtone()?.also { rt ->
            runCatching { rt.audioAttributes = alarmAttrs }
            runCatching { rt.isLooping = true }
            runCatching { rt.play() }
                .onFailure { Log.w(TAG, "Find Phone ringtone play failed: ${it.message}") }
        }

        synchronized(findPhoneLock) {
            findPhoneTimeoutJob?.cancel()
            findPhoneTimeoutJob = null
            runCatching { activeRingtone?.stop() }
            activeRingtone = ringtone
            findPhoneActive = true

            findPhoneTimeoutJob = scope.launch(Dispatchers.IO) {
                delay(clampedSecs * 1000L)
                stopFindPhone()
            }
        }

        postFindPhoneNotification()
        EcosystemStateHub.update { it.copy(findPhoneActive = true) }
        multiplexerProvider()?.let { mux ->
            sendContinuityJson(
                mux,
                ProtocolConstants.CONT_FIND_PHONE_STATE,
                ContinuityJson.findPhoneState(true)
            )
        }
    }

    private fun resolveAlarmRingtone(): Ringtone? {
        val candidateTypes = intArrayOf(
            RingtoneManager.TYPE_ALARM,
            RingtoneManager.TYPE_RINGTONE,
            RingtoneManager.TYPE_NOTIFICATION
        )
        for (type in candidateTypes) {
            val uri = runCatching { RingtoneManager.getDefaultUri(type) }.getOrNull() ?: continue
            val rt = runCatching { RingtoneManager.getRingtone(context, uri) }.getOrNull()
            if (rt != null) return rt
        }
        return null
    }

    private fun postFindPhoneNotification() {
        ensureFindPhoneChannel()

        val stopIntent = Intent(context, EcosystemForegroundService::class.java).apply {
            action = EcosystemForegroundService.ACTION_STOP_FIND_PHONE
        }
        val stopPi = PendingIntent.getForegroundService(
            context,
            FIND_PHONE_STOP_REQ_CODE,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val openAppIntent = Intent(context, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val openAppPi = PendingIntent.getActivity(
            context,
            FIND_PHONE_OPEN_REQ_CODE,
            openAppIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val notification = NotificationCompat.Builder(context, CHANNEL_FIND_PHONE_ID)
            .setSmallIcon(R.drawable.ic_stat_controid)
            .setContentTitle("Buscar teléfono activo")
            .setContentText("Controid está haciendo sonar este dispositivo")
            .setPriority(NotificationCompat.PRIORITY_MAX)
            .setCategory(NotificationCompat.CATEGORY_ALARM)
            .setOngoing(true)
            .setAutoCancel(false)
            .setContentIntent(openAppPi)
            .addAction(R.drawable.ic_stat_controid, "Detener timbre", stopPi)
            .build()

        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        runCatching { nm?.notify(FIND_PHONE_NOTIFICATION_ID, notification) }
    }

    private fun ensureHandoffChannel() {
        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (nm.getNotificationChannel(CHANNEL_HANDOFF_ID) != null) return
        val channel = NotificationChannel(
            CHANNEL_HANDOFF_ID,
            "Controid Handoff",
            NotificationManager.IMPORTANCE_HIGH
        ).apply {
            description = "Enlaces enviados desde tu PC Linux"
        }
        nm.createNotificationChannel(channel)
    }

    private fun ensureFindPhoneChannel() {
        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (nm.getNotificationChannel(CHANNEL_FIND_PHONE_ID) != null) return
        val channel = NotificationChannel(
            CHANNEL_FIND_PHONE_ID,
            "Controid Buscar Teléfono",
            NotificationManager.IMPORTANCE_HIGH
        ).apply {
            description = "Alerta para localizar tu dispositivo"
            setSound(null, null)
            enableVibration(true)
        }
        nm.createNotificationChannel(channel)
    }

    private fun sendSnapshotBounded(mux: Multiplexer, notifications: List<MirroredNotificationPayload>) {
        var subset = notifications
        var json = ContinuityJson.notificationSnapshot(subset)
        var utf8 = json.toByteArray(StandardCharsets.UTF_8)
        while (utf8.size + 1 > MAX_CONTINUITY_MSG_BYTES && subset.isNotEmpty()) {
            subset = subset.dropLast((subset.size / 4).coerceAtLeast(1))
            json = ContinuityJson.notificationSnapshot(subset)
            utf8 = json.toByteArray(StandardCharsets.UTF_8)
        }
        sendContinuityBytes(mux, ProtocolConstants.CONT_NOTIF_SNAPSHOT, utf8)
    }

    private fun sendContinuityJson(mux: Multiplexer, opcode: Byte, json: String) {
        val body = json.toByteArray(StandardCharsets.UTF_8)
        if (body.size + 1 > MAX_CONTINUITY_MSG_BYTES) {
            Log.w(TAG, "Dropped oversized continuity message opcode=0x%02X (%d bytes)".format(opcode, body.size))
            return
        }
        sendContinuityBytes(mux, opcode, body)
    }

    private fun sendContinuityBytes(mux: Multiplexer, opcode: Byte, body: ByteArray) {
        scope.launch(serialSendDispatcher) {
            sendMutex.withLock {
                if (multiplexerProvider() !== mux) return@withLock
                val payload = ByteArray(1 + body.size)
                payload[0] = opcode
                System.arraycopy(body, 0, payload, 1, body.size)

                val sid = allocateStreamId().toShort()
                val maxChunk = ProtocolConstants.MAX_PAYLOAD_SIZE
                var offset = 0
                var seq = 0
                while (offset < payload.size) {
                    val end = (offset + maxChunk).coerceAtMost(payload.size)
                    var flags = ProtocolConstants.FLAG_URGENT.toInt()
                    if (offset == 0) flags = flags or ProtocolConstants.FLAG_START.toInt()
                    if (end >= payload.size) flags = flags or ProtocolConstants.FLAG_END.toInt()
                    val chunk = payload.copyOfRange(offset, end)
                    offset = end
                    val frame = Frame(
                        channelId = ProtocolConstants.CHANNEL_CONTINUITY,
                        streamId = sid,
                        flags = flags.toShort(),
                        sequenceNumber = seq++,
                        payload = chunk
                    )
                    runCatching { mux.sendFrame(frame, highPriority = true) }
                        .onFailure { return@withLock }
                }
            }
        }
    }

    private fun allocateStreamId(): Int {
        while (true) {
            val cur = nextStreamId.get()
            val normalized = if (cur < STREAM_ID_MIN || cur > STREAM_ID_MAX) STREAM_ID_MIN else cur
            val next = if (normalized >= STREAM_ID_MAX) STREAM_ID_MIN else normalized + 1
            if (nextStreamId.compareAndSet(cur, next)) {
                return normalized
            }
        }
    }

    companion object {
        private const val TAG = "ContinuityController"
        private const val STREAM_ID_MIN = 0x4001
        private const val STREAM_ID_MAX = 0x7FFE
        private const val MAX_CONTINUITY_MSG_BYTES = 256 * 1024

        private const val MIN_FIND_PHONE_SECS = 3
        private const val MAX_FIND_PHONE_SECS = 60

        private const val CHANNEL_HANDOFF_ID = "controid_handoff"
        private const val CHANNEL_FIND_PHONE_ID = "controid_find_phone"
        private const val HANDOFF_NOTIFICATION_BASE_ID = 2100
        private const val FIND_PHONE_NOTIFICATION_ID = 1002
        private const val FIND_PHONE_STOP_REQ_CODE = 1003
        private const val FIND_PHONE_OPEN_REQ_CODE = 1004
    }
}

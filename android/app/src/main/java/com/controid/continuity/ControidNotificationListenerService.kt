package com.controid.continuity

import android.app.ActivityOptions
import android.app.Notification
import android.app.PendingIntent
import android.app.Person
import android.app.RemoteInput
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioManager
import android.media.MediaMetadata
import android.media.session.MediaController
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Parcelable
import android.os.SystemClock
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Log
import android.view.KeyEvent
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.roundToInt

/**
 * Thread-safe bridge connecting [ControidNotificationListenerService] events and commands
 * with [ContinuityController], independent of service bind/start ordering.
 */
object NotificationListenerBridge {

    interface Listener {
        fun onPosted(payload: MirroredNotificationPayload)
        fun onRemoved(key: String)
        fun onSnapshot(notifications: List<MirroredNotificationPayload>)
        fun onMediaStateChanged(state: PhoneMediaStatePayload)
        fun onServiceConnectedChanged(connected: Boolean)
    }

    private val serviceRef = AtomicReference<ControidNotificationListenerService?>(null)
    private val listenerRef = AtomicReference<Listener?>(null)

    fun setListener(listener: Listener?) {
        listenerRef.set(listener)
    }

    fun isConnected(): Boolean = serviceRef.get()?.isListenerConnectedNow() == true

    fun isNotificationAccessEnabled(context: Context): Boolean {
        val enabledPackages = runCatching {
            NotificationManagerCompat.getEnabledListenerPackages(context)
        }.getOrDefault(emptySet())
        if (context.packageName in enabledPackages) {
            return true
        }
        val flat = runCatching {
            Settings.Secure.getString(context.contentResolver, "enabled_notification_listeners")
        }.getOrNull().orEmpty()
        if (flat.isBlank()) return false
        val component = ComponentName(context, ControidNotificationListenerService::class.java)
        val fullName = component.flattenToString()
        val shortName = component.flattenToShortString()
        return flat.split(':').any { raw ->
            val trimmed = raw.trim()
            trimmed.equals(fullName, ignoreCase = true) ||
                trimmed.equals(shortName, ignoreCase = true)
        }
    }

    fun dismissNotification(key: String) {
        serviceRef.get()?.dismissNotification(key)
    }

    fun replyToNotification(key: String, text: String): Boolean {
        return serviceRef.get()?.replyToNotification(key, text) == true
    }

    fun triggerNotificationAction(key: String, actionId: String): Boolean {
        return serviceRef.get()?.triggerNotificationAction(key, actionId) == true
    }

    fun snapshotActiveNotifications(): List<MirroredNotificationPayload> {
        return serviceRef.get()?.snapshotActiveNotifications().orEmpty()
    }

    fun currentMediaState(context: Context): PhoneMediaStatePayload {
        return serviceRef.get()?.buildCurrentMediaState()
            ?: buildAudioOnlyMediaState(context)
    }

    fun controlMedia(context: Context, action: String): PhoneMediaStatePayload {
        val svc = serviceRef.get()
        if (svc != null) {
            return svc.controlMedia(action)
        }
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        when (action) {
            "play_pause" -> dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE)
            "next" -> dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_NEXT)
            "prev" -> dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PREVIOUS)
            "volume_up" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_RAISE, 0)
            }
            "volume_down" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_LOWER, 0)
            }
            "mute" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_TOGGLE_MUTE, 0)
            }
        }
        return buildAudioOnlyMediaState(context)
    }

    internal fun attachService(service: ControidNotificationListenerService) {
        serviceRef.set(service)
    }

    internal fun detachService(service: ControidNotificationListenerService) {
        serviceRef.compareAndSet(service, null)
    }

    internal fun notifyPosted(payload: MirroredNotificationPayload) {
        listenerRef.get()?.onPosted(payload)
    }

    internal fun notifyRemoved(key: String) {
        listenerRef.get()?.onRemoved(key)
    }

    internal fun notifySnapshot(notifications: List<MirroredNotificationPayload>) {
        listenerRef.get()?.onSnapshot(notifications)
    }

    internal fun notifyMediaStateChanged(state: PhoneMediaStatePayload) {
        listenerRef.get()?.onMediaStateChanged(state)
    }

    internal fun notifyServiceConnectedChanged(connected: Boolean) {
        listenerRef.get()?.onServiceConnectedChanged(connected)
    }

    internal fun buildAudioOnlyMediaState(context: Context): PhoneMediaStatePayload {
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        val maxVol = am?.getStreamMaxVolume(AudioManager.STREAM_MUSIC)?.coerceAtLeast(1) ?: 1
        val curVol = am?.getStreamVolume(AudioManager.STREAM_MUSIC)?.coerceIn(0, maxVol) ?: 0
        val volumePct = ((curVol * 100f) / maxVol).roundToInt().coerceIn(0, 100)
        val muted = runCatching { am?.isStreamMute(AudioManager.STREAM_MUSIC) == true }.getOrDefault(false)
        return PhoneMediaStatePayload(
            playing = false,
            title = "",
            artist = "",
            album = "",
            app = "",
            volumePct = volumePct,
            muted = muted
        )
    }

    internal fun dispatchMediaKey(am: AudioManager?, keyCode: Int) {
        if (am == null) return
        val now = SystemClock.uptimeMillis()
        runCatching {
            am.dispatchMediaKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_DOWN, keyCode, 0))
            am.dispatchMediaKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_UP, keyCode, 0))
        }
    }
}

class ControidNotificationListenerService : NotificationListenerService() {

    private data class CachedReplyTarget(
        val pendingIntent: PendingIntent,
        val remoteInput: RemoteInput
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val listenerConnected = AtomicBoolean(false)
    private val mediaMonitoringStarted = AtomicBoolean(false)
    private val volumeReceiverRegistered = AtomicBoolean(false)

    private val appNameCache = ConcurrentHashMap<String, String>()
    private val targetLock = Any()
    private val mirroredKeys = ConcurrentHashMap.newKeySet<String>()
    private val replyTargets = ConcurrentHashMap<String, CachedReplyTarget>()
    private val actionTargets = ConcurrentHashMap<String, PendingIntent>()

    private val mediaLock = Any()
    private val activeControllers = mutableListOf<MediaController>()
    private val registeredCallbacks = mutableMapOf<MediaController, MediaController.Callback>()

    @Volatile
    private var lastPublishedMediaState: PhoneMediaStatePayload? = null

    private val sessionsChangedListener =
        MediaSessionManager.OnActiveSessionsChangedListener { controllers ->
            updateActiveControllers(controllers.orEmpty())
        }

    private val volumeReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            val action = intent?.action ?: return
            if (action == ACTION_VOLUME_CHANGED || action == ACTION_STREAM_MUTE_CHANGED) {
                val streamType = intent.getIntExtra(EXTRA_VOLUME_STREAM_TYPE, AudioManager.STREAM_MUSIC)
                if (streamType == AudioManager.STREAM_MUSIC) {
                    publishMediaStateIfChanged(force = false)
                }
            }
        }
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        listenerConnected.set(true)
        NotificationListenerBridge.attachService(this)
        startMediaMonitoring()
        val snapshot = snapshotActiveNotifications()
        NotificationListenerBridge.notifyServiceConnectedChanged(true)
        NotificationListenerBridge.notifySnapshot(snapshot)
        publishMediaStateIfChanged(force = true)
    }

    override fun onListenerDisconnected() {
        listenerConnected.set(false)
        stopMediaMonitoring()
        clearCaches()
        NotificationListenerBridge.notifyServiceConnectedChanged(false)
        NotificationListenerBridge.detachService(this)
        super.onListenerDisconnected()
    }

    override fun onDestroy() {
        listenerConnected.set(false)
        stopMediaMonitoring()
        clearCaches()
        NotificationListenerBridge.detachService(this)
        super.onDestroy()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        var removedKey: String? = null
        val payload = synchronized(targetLock) {
            val extracted = extractNotificationLocked(sbn)
            if (extracted == null) {
                clearCachedTargetsForKey(sbn.key)
                if (mirroredKeys.remove(sbn.key)) {
                    removedKey = sbn.key
                }
            } else {
                mirroredKeys.add(sbn.key)
            }
            extracted
        }
        if (payload == null) {
            removedKey?.let(NotificationListenerBridge::notifyRemoved)
            return
        }
        NotificationListenerBridge.notifyPosted(payload)
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val shouldNotify = synchronized(targetLock) {
            clearCachedTargetsForKey(sbn.key)
            val wasMirrored = mirroredKeys.remove(sbn.key)
            val flags = sbn.notification?.flags ?: 0
            val filteredOut = sbn.packageName == packageName ||
                (flags and SUPPRESSED_FLAGS_MASK) != 0
            wasMirrored || !filteredOut
        }
        if (shouldNotify) {
            NotificationListenerBridge.notifyRemoved(sbn.key)
        }
    }

    internal fun isListenerConnectedNow(): Boolean = listenerConnected.get()

    internal fun dismissNotification(key: String) {
        if (!listenerConnected.get() || key.isBlank()) return
        runCatching { cancelNotification(key) }
            .onFailure { Log.w(TAG, "cancelNotification failed for $key: ${it.message}") }
    }

    internal fun replyToNotification(key: String, text: String): Boolean {
        if (key.isBlank() || text.isBlank()) return false
        val target = replyTargets[key] ?: return false
        val fillInIntent = Intent()
        val results = Bundle().apply {
            putCharSequence(target.remoteInput.resultKey, text)
        }
        RemoteInput.addResultsToIntent(arrayOf(target.remoteInput), fillInIntent, results)
        return sendPendingIntentSafe(target.pendingIntent, fillInIntent)
    }

    internal fun triggerNotificationAction(key: String, actionId: String): Boolean {
        if (key.isBlank() || actionId.isBlank()) return false
        val pi = actionTargets["$key:$actionId"] ?: return false
        return sendPendingIntentSafe(pi, null)
    }

    internal fun snapshotActiveNotifications(): List<MirroredNotificationPayload> {
        if (!listenerConnected.get()) return emptyList()
        val active = runCatching { activeNotifications }.getOrNull() ?: return emptyList()
        return synchronized(targetLock) {
            val newKeys = HashSet<String>(active.size)
            val result = ArrayList<MirroredNotificationPayload>(active.size)
            for (sbn in active) {
                val payload = extractNotificationLocked(sbn)
                if (payload != null) {
                    newKeys.add(sbn.key)
                    result.add(payload)
                }
            }
            val staleKeys = (mirroredKeys + replyTargets.keys).filter { it !in newKeys }
            for (stale in staleKeys) {
                mirroredKeys.remove(stale)
                clearCachedTargetsForKey(stale)
            }
            mirroredKeys.addAll(newKeys)
            result
        }
    }

    internal fun buildCurrentMediaState(): PhoneMediaStatePayload {
        val audioBaseline = NotificationListenerBridge.buildAudioOnlyMediaState(this)
        val controller = synchronized(mediaLock) {
            selectPrimaryControllerLocked()
        } ?: return audioBaseline

        val pbState = runCatching { controller.playbackState?.state }.getOrNull()
        val playing = pbState == PlaybackState.STATE_PLAYING || pbState == PlaybackState.STATE_BUFFERING
        val meta = runCatching { controller.metadata }.getOrNull()
        val title = meta?.getString(MediaMetadata.METADATA_KEY_TITLE)?.trim().orEmpty()
        val artist = (
            meta?.getString(MediaMetadata.METADATA_KEY_ARTIST)
                ?: meta?.getString(MediaMetadata.METADATA_KEY_ALBUM_ARTIST)
            )?.trim().orEmpty()
        val album = meta?.getString(MediaMetadata.METADATA_KEY_ALBUM)?.trim().orEmpty()
        val app = runCatching { controller.packageName }.getOrNull()
            ?.takeIf { it.isNotBlank() }
            ?.let(::resolveAppName)
            .orEmpty()

        return audioBaseline.copy(
            playing = playing,
            title = title,
            artist = artist,
            album = album,
            app = app
        )
    }

    internal fun controlMedia(action: String): PhoneMediaStatePayload {
        val am = getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        val controller = synchronized(mediaLock) { selectPrimaryControllerLocked() }
        when (action) {
            "play_pause" -> {
                if (controller != null) {
                    val state = runCatching { controller.playbackState?.state }.getOrNull()
                    runCatching {
                        if (state == PlaybackState.STATE_PLAYING || state == PlaybackState.STATE_BUFFERING) {
                            controller.transportControls.pause()
                        } else {
                            controller.transportControls.play()
                        }
                    }.onFailure {
                        NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE)
                    }
                } else {
                    NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE)
                }
            }

            "next" -> {
                if (controller != null) {
                    runCatching { controller.transportControls.skipToNext() }
                        .onFailure {
                            NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_NEXT)
                        }
                } else {
                    NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_NEXT)
                }
            }

            "prev" -> {
                if (controller != null) {
                    runCatching { controller.transportControls.skipToPrevious() }
                        .onFailure {
                            NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PREVIOUS)
                        }
                } else {
                    NotificationListenerBridge.dispatchMediaKey(am, KeyEvent.KEYCODE_MEDIA_PREVIOUS)
                }
            }

            "volume_up" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_RAISE, 0)
            }

            "volume_down" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_LOWER, 0)
            }

            "mute" -> runCatching {
                am?.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_TOGGLE_MUTE, 0)
            }
        }
        return publishMediaStateIfChanged(force = true)
    }

    private fun extractNotificationLocked(sbn: StatusBarNotification): MirroredNotificationPayload? {
        if (sbn.packageName == packageName) return null
        val notif = sbn.notification ?: return null
        if ((notif.flags and SUPPRESSED_FLAGS_MASK) != 0) return null

        val extras = notif.extras ?: Bundle.EMPTY
        val convTitle = extras.getCharSequence(Notification.EXTRA_CONVERSATION_TITLE)
            ?.toString()?.trim()?.takeIf { it.isNotBlank() }
        val extraTitle = extras.getCharSequence(Notification.EXTRA_TITLE)
            ?.toString()?.trim()?.takeIf { it.isNotBlank() }
        val rawTitle = convTitle ?: extraTitle

        val msgText = extractMessagingLastLine(extras, convTitle)
        val bigText = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)
            ?.toString()?.trim()?.takeIf { it.isNotBlank() }
        val plainText = extras.getCharSequence(Notification.EXTRA_TEXT)
            ?.toString()?.trim()?.takeIf { it.isNotBlank() }
        val text = msgText ?: bigText ?: plainText ?: ""

        if (rawTitle.isNullOrBlank() && text.isBlank()) return null

        val appName = resolveAppName(sbn.packageName)
        val title = rawTitle ?: appName
        val subText = extras.getCharSequence(Notification.EXTRA_SUB_TEXT)
            ?.toString()?.trim()?.takeIf { it.isNotBlank() }
        val timestampMs = if (sbn.postTime > 0L) sbn.postTime else System.currentTimeMillis()

        clearCachedTargetsForKey(sbn.key)
        var canReply = false
        var replyLabel: String? = null
        val buttonActions = ArrayList<NotificationActionItem>(MAX_NOTIFICATION_ACTIONS)

        val rawActions = notif.actions ?: emptyArray()
        for (action in rawActions) {
            val actionIntent = action.actionIntent ?: continue
            val freeFormInput = action.remoteInputs?.firstOrNull { it.allowFreeFormInput }
            if (freeFormInput != null) {
                if (!canReply) {
                    replyTargets[sbn.key] = CachedReplyTarget(actionIntent, freeFormInput)
                    canReply = true
                    replyLabel = action.title?.toString()?.trim()?.takeIf { it.isNotBlank() }
                        ?: freeFormInput.label?.toString()?.trim()?.takeIf { it.isNotBlank() }
                        ?: "Responder"
                }
            } else if (buttonActions.size < MAX_NOTIFICATION_ACTIONS) {
                val label = action.title?.toString()?.trim()?.takeIf { it.isNotBlank() } ?: continue
                val idx = buttonActions.size
                actionTargets["${sbn.key}:$idx"] = actionIntent
                buttonActions.add(NotificationActionItem(id = idx.toString(), label = label))
            }
        }

        return MirroredNotificationPayload(
            key = sbn.key,
            packageName = sbn.packageName,
            appName = appName,
            title = title,
            text = text,
            subText = subText,
            timestampMs = timestampMs,
            clearable = sbn.isClearable,
            canReply = canReply,
            replyLabel = replyLabel,
            actions = buttonActions
        )
    }

    private fun extractMessagingLastLine(extras: Bundle, conversationTitle: String?): String? {
        val rawMessages = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelableArray(Notification.EXTRA_MESSAGES, Parcelable::class.java)
        } else {
            @Suppress("DEPRECATION")
            extras.getParcelableArray(Notification.EXTRA_MESSAGES)
        } ?: return null

        val lastBundle = rawMessages.lastOrNull() as? Bundle ?: return null
        val msgText = lastBundle.getCharSequence("text")?.toString()?.trim()
            ?.takeIf { it.isNotBlank() } ?: return null

        val senderPerson = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            lastBundle.getParcelable("sender_person", Person::class.java)
        } else {
            @Suppress("DEPRECATION")
            lastBundle.getParcelable<Person>("sender_person")
        }
        val senderName = senderPerson?.name?.toString()?.trim()?.takeIf { it.isNotBlank() }
            ?: lastBundle.getCharSequence("sender")?.toString()?.trim()?.takeIf { it.isNotBlank() }

        return if (!conversationTitle.isNullOrBlank() &&
            !senderName.isNullOrBlank() &&
            !senderName.equals(conversationTitle, ignoreCase = true)
        ) {
            "$senderName: $msgText"
        } else {
            msgText
        }
    }

    private fun resolveAppName(pkg: String): String {
        appNameCache[pkg]?.let { return it }
        val resolved = runCatching {
            val ai = packageManager.getApplicationInfo(pkg, 0)
            packageManager.getApplicationLabel(ai).toString()
        }.getOrNull()?.trim()?.takeIf { it.isNotBlank() } ?: pkg
        if (appNameCache.size > 512) {
            appNameCache.clear()
        }
        appNameCache[pkg] = resolved
        return resolved
    }

    private fun clearCachedTargetsForKey(key: String) {
        replyTargets.remove(key)
        for (idx in 0 until MAX_NOTIFICATION_ACTIONS) {
            actionTargets.remove("$key:$idx")
        }
    }

    private fun clearCaches() {
        mirroredKeys.clear()
        replyTargets.clear()
        actionTargets.clear()
        lastPublishedMediaState = null
    }

    private fun sendPendingIntentSafe(pi: PendingIntent, fillInIntent: Intent?): Boolean {
        return runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                val options = ActivityOptions.makeBasic().apply {
                    @Suppress("DEPRECATION")
                    setPendingIntentBackgroundActivityStartMode(
                        ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED
                    )
                }
                pi.send(this, 0, fillInIntent, null, null, null, options.toBundle())
            } else if (fillInIntent != null) {
                pi.send(this, 0, fillInIntent)
            } else {
                pi.send()
            }
            true
        }.getOrElse { err ->
            Log.w(TAG, "PendingIntent dispatch failed: ${err.message}")
            false
        }
    }

    private fun startMediaMonitoring() {
        if (!mediaMonitoringStarted.compareAndSet(false, true)) return

        if (volumeReceiverRegistered.compareAndSet(false, true)) {
            val filter = IntentFilter().apply {
                addAction(ACTION_VOLUME_CHANGED)
                addAction(ACTION_STREAM_MUTE_CHANGED)
            }
            runCatching {
                ContextCompat.registerReceiver(
                    this,
                    volumeReceiver,
                    filter,
                    ContextCompat.RECEIVER_EXPORTED
                )
            }.onFailure {
                volumeReceiverRegistered.set(false)
            }
        }

        val msm = getSystemService(Context.MEDIA_SESSION_SERVICE) as? MediaSessionManager ?: return
        val component = ComponentName(this, ControidNotificationListenerService::class.java)
        runCatching {
            msm.addOnActiveSessionsChangedListener(sessionsChangedListener, component, mainHandler)
            val initial = msm.getActiveSessions(component).orEmpty()
            updateActiveControllers(initial)
        }.onFailure { err ->
            Log.w(TAG, "MediaSessionManager unavailable: ${err.message}")
        }
    }

    private fun stopMediaMonitoring() {
        if (!mediaMonitoringStarted.compareAndSet(true, false)) return

        if (volumeReceiverRegistered.compareAndSet(true, false)) {
            runCatching { unregisterReceiver(volumeReceiver) }
        }

        val msm = getSystemService(Context.MEDIA_SESSION_SERVICE) as? MediaSessionManager
        runCatching { msm?.removeOnActiveSessionsChangedListener(sessionsChangedListener) }

        synchronized(mediaLock) {
            for ((controller, cb) in registeredCallbacks) {
                runCatching { controller.unregisterCallback(cb) }
            }
            registeredCallbacks.clear()
            activeControllers.clear()
        }
    }

    private fun updateActiveControllers(controllers: List<MediaController>) {
        synchronized(mediaLock) {
            for ((controller, cb) in registeredCallbacks) {
                runCatching { controller.unregisterCallback(cb) }
            }
            registeredCallbacks.clear()
            activeControllers.clear()

            for (controller in controllers) {
                val cb = object : MediaController.Callback() {
                    override fun onPlaybackStateChanged(state: PlaybackState?) {
                        publishMediaStateIfChanged(force = false)
                    }

                    override fun onMetadataChanged(metadata: MediaMetadata?) {
                        publishMediaStateIfChanged(force = false)
                    }

                    override fun onAudioInfoChanged(info: MediaController.PlaybackInfo) {
                        publishMediaStateIfChanged(force = false)
                    }

                    override fun onSessionDestroyed() {
                        synchronized(mediaLock) {
                            registeredCallbacks.remove(controller)?.let {
                                runCatching { controller.unregisterCallback(it) }
                            }
                            activeControllers.remove(controller)
                        }
                        publishMediaStateIfChanged(force = false)
                    }
                }
                runCatching {
                    controller.registerCallback(cb, mainHandler)
                    activeControllers.add(controller)
                    registeredCallbacks[controller] = cb
                }
            }
        }
        publishMediaStateIfChanged(force = false)
    }

    private fun selectPrimaryControllerLocked(): MediaController? {
        if (activeControllers.isEmpty()) return null
        return activeControllers.firstOrNull { ctrl ->
            val st = runCatching { ctrl.playbackState?.state }.getOrNull()
            st == PlaybackState.STATE_PLAYING || st == PlaybackState.STATE_BUFFERING
        } ?: activeControllers.firstOrNull { ctrl ->
            val st = runCatching { ctrl.playbackState?.state }.getOrNull()
            st == PlaybackState.STATE_PAUSED
        } ?: activeControllers.firstOrNull { ctrl ->
            !runCatching { ctrl.metadata?.getString(MediaMetadata.METADATA_KEY_TITLE) }.getOrNull().isNullOrBlank()
        } ?: activeControllers.firstOrNull()
    }

    private fun publishMediaStateIfChanged(force: Boolean): PhoneMediaStatePayload {
        val state = buildCurrentMediaState()
        val prev = lastPublishedMediaState
        if (force || prev != state) {
            lastPublishedMediaState = state
            NotificationListenerBridge.notifyMediaStateChanged(state)
        }
        return state
    }

    companion object {
        private const val TAG = "ControidNotifListener"
        private const val MAX_NOTIFICATION_ACTIONS = 3
        private const val SUPPRESSED_FLAGS_MASK =
            Notification.FLAG_GROUP_SUMMARY or
                Notification.FLAG_FOREGROUND_SERVICE or
                Notification.FLAG_ONGOING_EVENT

        private const val ACTION_VOLUME_CHANGED = "android.media.VOLUME_CHANGED_ACTION"
        private const val ACTION_STREAM_MUTE_CHANGED = "android.media.STREAM_MUTE_CHANGED_ACTION"
        private const val EXTRA_VOLUME_STREAM_TYPE = "android.media.EXTRA_VOLUME_STREAM_TYPE"
    }
}

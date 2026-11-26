package com.controid.continuity

import android.net.Uri
import java.util.Locale
import org.json.JSONArray
import org.json.JSONObject

private const val MAX_HANDOFF_URL_LENGTH = 2048
private val ALLOWED_HANDOFF_SCHEMES = setOf("http", "https", "mailto", "tel", "geo")

data class NotificationActionItem(
    val id: String,
    val label: String
) {
    fun toJson(): JSONObject = JSONObject()
        .put("id", id)
        .put("label", label)
}

data class MirroredNotificationPayload(
    val key: String,
    val packageName: String,
    val appName: String,
    val title: String,
    val text: String,
    val subText: String? = null,
    val timestampMs: Long,
    val clearable: Boolean,
    val canReply: Boolean,
    val replyLabel: String? = null,
    val actions: List<NotificationActionItem> = emptyList()
) {
    fun toJson(): JSONObject {
        val actionsArray = JSONArray()
        for (action in actions) {
            actionsArray.put(action.toJson())
        }
        return JSONObject()
            .put("key", key)
            .put("package", packageName)
            .put("app_name", appName)
            .put("title", title)
            .put("text", text)
            .put("sub_text", subText ?: JSONObject.NULL)
            .put("timestamp_ms", timestampMs)
            .put("clearable", clearable)
            .put("can_reply", canReply)
            .put("reply_label", replyLabel ?: JSONObject.NULL)
            .put("actions", actionsArray)
    }

    fun toJsonString(): String = toJson().toString()
}

data class PhoneMediaStatePayload(
    val playing: Boolean = false,
    val title: String = "",
    val artist: String = "",
    val album: String = "",
    val app: String = "",
    val volumePct: Int = 0,
    val muted: Boolean = false
) {
    fun toJson(): JSONObject = JSONObject()
        .put("playing", playing)
        .put("title", title)
        .put("artist", artist)
        .put("album", album)
        .put("app", app)
        .put("volume_pct", volumePct.coerceIn(0, 100))
        .put("muted", muted)

    fun toJsonString(): String = toJson().toString()
}

data class HandoffUrlPayload(
    val url: String,
    val title: String? = null
) {
    fun toJson(): JSONObject = JSONObject()
        .put("url", url)
        .put("title", title ?: JSONObject.NULL)

    fun toJsonString(): String = toJson().toString()

    companion object {
        fun fromJson(json: String): HandoffUrlPayload? {
            val obj = runCatching { JSONObject(json) }.getOrNull() ?: return null
            val rawUrl = obj.optString("url", "")
            if (rawUrl.isEmpty()) return null
            val rawTitle = if (obj.has("title") && !obj.isNull("title")) {
                obj.optString("title", "").trim().takeIf { it.isNotBlank() }
            } else {
                null
            }
            return HandoffUrlPayload(url = rawUrl, title = rawTitle)
        }
    }
}

/**
 * Validates and normalizes an incoming or outgoing handoff URL.
 * Allows only `http`, `https`, `mailto`, `tel`, `geo` schemes (case-insensitive)
 * and rejects whitespace, control characters, or lengths > 2048.
 */
fun sanitizeHandoffUrl(raw: String): String? {
    if (raw.isEmpty() || raw.length > MAX_HANDOFF_URL_LENGTH) return null
    for (ch in raw) {
        if (ch.isWhitespace() || ch.isISOControl() || ch.code < 0x20 || ch.code == 0x7F) {
            return null
        }
    }

    val colonIdx = raw.indexOf(':')
    if (colonIdx <= 0 || colonIdx >= raw.length - 1) return null

    val scheme = raw.substring(0, colonIdx).lowercase(Locale.ROOT)
    if (scheme !in ALLOWED_HANDOFF_SCHEMES) return null

    val ssp = raw.substring(colonIdx + 1)
    if (ssp.isEmpty()) return null

    val normalized = scheme + raw.substring(colonIdx)
    when (scheme) {
        "http", "https" -> {
            if (!ssp.startsWith("//") || ssp.length <= 2) return null
            val authority = ssp.substring(2).substringBefore('/').substringBefore('?').substringBefore('#')
            val hostPart = authority.substringAfterLast('@')
            if (hostPart.isBlank()) return null
            val parsedHost = runCatching { Uri.parse(normalized).host }.getOrNull()
            if (parsedHost.isNullOrBlank()) return null
        }

        "mailto", "tel", "geo" -> {
            if (ssp.startsWith("//")) return null
        }
    }

    val parsedScheme = runCatching { Uri.parse(normalized).scheme?.lowercase(Locale.ROOT) }.getOrNull()
    if (parsedScheme != scheme) return null

    return normalized
}

internal object ContinuityJson {
    fun notificationRemoved(key: String): String =
        JSONObject().put("key", key).toString()

    fun notificationSnapshot(notifications: List<MirroredNotificationPayload>): String {
        val arr = JSONArray()
        for (item in notifications) {
            arr.put(item.toJson())
        }
        return JSONObject().put("notifications", arr).toString()
    }

    fun findPhoneState(active: Boolean): String =
        JSONObject().put("active", active).toString()

    fun parseKeyOnly(raw: String): String? {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
        return obj.optString("key", "").takeIf { it.isNotBlank() }
    }

    fun parseReplyCommand(raw: String): Pair<String, String>? {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
        val key = obj.optString("key", "").takeIf { it.isNotBlank() } ?: return null
        val text = obj.optString("text", "")
        if (text.isBlank()) return null
        return key to text
    }

    fun parseActionCommand(raw: String): Pair<String, String>? {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
        val key = obj.optString("key", "").takeIf { it.isNotBlank() } ?: return null
        val actionId = obj.optString("action_id", "").takeIf { it.isNotBlank() } ?: return null
        return key to actionId
    }

    fun parseFindPhoneCommand(raw: String): Pair<Boolean, Int>? {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
        val active = obj.optBoolean("active", true)
        val durationSecs = obj.optInt("duration_secs", 15).coerceIn(3, 60)
        return active to durationSecs
    }

    fun parseMediaControlAction(raw: String): String? {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
        return obj.optString("action", "").trim().takeIf { it.isNotBlank() }
    }
}

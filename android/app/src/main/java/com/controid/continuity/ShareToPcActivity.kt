package com.controid.continuity

import android.content.ClipData
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.core.content.ContextCompat
import androidx.core.content.IntentCompat
import com.controid.service.EcosystemForegroundService
import com.controid.service.EcosystemStateHub

class ShareToPcActivity : ComponentActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        handleShareIntent(intent)
        finish()
    }

    private fun handleShareIntent(incoming: Intent?) {
        if (incoming == null) return
        when (incoming.action) {
            Intent.ACTION_SEND -> {
                val streamUri = IntentCompat.getParcelableExtra(
                    incoming,
                    Intent.EXTRA_STREAM,
                    Uri::class.java
                )
                if (streamUri != null) {
                    forwardFileUris(listOf(streamUri))
                    return
                }

                val rawText = incoming.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()?.trim()
                if (!rawText.isNullOrBlank()) {
                    val subject = incoming.getCharSequenceExtra(Intent.EXTRA_SUBJECT)?.toString()?.trim()
                        ?.takeIf { it.isNotBlank() }
                    forwardTextOrUrl(rawText, subject)
                    return
                }

                val clipUris = extractClipUris(incoming)
                if (clipUris.isNotEmpty()) {
                    forwardFileUris(clipUris)
                    return
                }

                Toast.makeText(this, "No hay texto, enlace ni archivo para enviar", Toast.LENGTH_SHORT).show()
            }

            Intent.ACTION_SEND_MULTIPLE -> {
                val extraUris = IntentCompat.getParcelableArrayListExtra(
                    incoming,
                    Intent.EXTRA_STREAM,
                    Uri::class.java
                )?.filterNotNull().orEmpty()
                val uris = (if (extraUris.isNotEmpty()) extraUris else extractClipUris(incoming)).distinct()
                if (uris.isNotEmpty()) {
                    forwardFileUris(uris)
                    return
                }

                val rawText = incoming.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()?.trim()
                if (!rawText.isNullOrBlank()) {
                    val subject = incoming.getCharSequenceExtra(Intent.EXTRA_SUBJECT)?.toString()?.trim()
                        ?.takeIf { it.isNotBlank() }
                    forwardTextOrUrl(rawText, subject)
                    return
                }

                Toast.makeText(this, "No hay archivos para enviar", Toast.LENGTH_SHORT).show()
            }
        }
    }

    private fun forwardFileUris(uris: List<Uri>) {
        if (uris.isEmpty()) return
        val clipData = ClipData.newRawUri("ControidFiles", uris.first()).apply {
            for (i in 1 until uris.size) {
                addItem(ClipData.Item(uris[i]))
            }
        }
        val serviceIntent = Intent(this, EcosystemForegroundService::class.java).apply {
            action = EcosystemForegroundService.ACTION_SEND_FILE_URIS
            putParcelableArrayListExtra(
                EcosystemForegroundService.EXTRA_FILE_URIS,
                ArrayList(uris)
            )
            this.clipData = clipData
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        startServiceCompat(serviceIntent)

        val connected = EcosystemStateHub.snapshot.value.tcpAuthenticated
        val toastMessage = when {
            !connected -> "Sin conexión activa con el PC"
            uris.size == 1 -> "Enviando archivo al PC"
            else -> "Enviando ${uris.size} archivos al PC"
        }
        Toast.makeText(this, toastMessage, Toast.LENGTH_SHORT).show()
    }

    private fun forwardTextOrUrl(rawText: String, subject: String?) {
        val extractedUrl = extractFirstHttpUrl(rawText)
        val connected = EcosystemStateHub.snapshot.value.tcpAuthenticated

        val serviceIntent = if (extractedUrl != null) {
            Intent(this, EcosystemForegroundService::class.java).apply {
                action = EcosystemForegroundService.ACTION_SEND_HANDOFF_URL
                putExtra(EcosystemForegroundService.EXTRA_HANDOFF_URL, extractedUrl)
                if (subject != null) {
                    putExtra(EcosystemForegroundService.EXTRA_HANDOFF_TITLE, subject)
                }
            }
        } else {
            Intent(this, EcosystemForegroundService::class.java).apply {
                action = EcosystemForegroundService.ACTION_SEND_SHARED_TEXT
                putExtra(EcosystemForegroundService.EXTRA_SHARED_TEXT, rawText)
            }
        }

        startServiceCompat(serviceIntent)

        val toastMessage = when {
            !connected -> "Sin conexión activa con el PC"
            extractedUrl != null -> "Enviando enlace al PC"
            else -> "Enviando texto al portapapeles del PC"
        }
        Toast.makeText(this, toastMessage, Toast.LENGTH_SHORT).show()
    }

    private fun startServiceCompat(serviceIntent: Intent) {
        runCatching {
            ContextCompat.startForegroundService(this, serviceIntent)
        }.onFailure {
            runCatching { startService(serviceIntent) }
        }
    }

    private fun extractClipUris(incoming: Intent): List<Uri> {
        val clip = incoming.clipData ?: return emptyList()
        val result = ArrayList<Uri>(clip.itemCount)
        for (i in 0 until clip.itemCount) {
            clip.getItemAt(i)?.uri?.let { result.add(it) }
        }
        return result
    }

    private fun extractFirstHttpUrl(text: String): String? {
        for (match in HTTP_URL_REGEX.findAll(text)) {
            var candidate = match.value.trimEnd('.', ',', ';', ':', '!', '?')
            while (candidate.endsWith(')') &&
                candidate.count { it == ')' } > candidate.count { it == '(' }
            ) {
                candidate = candidate.dropLast(1)
            }
            val sanitized = sanitizeHandoffUrl(candidate)
            if (sanitized != null) {
                return sanitized
            }
        }
        return null
    }

    companion object {
        private val HTTP_URL_REGEX = Regex(
            """https?://[^\s<>"'\[\]{}|\\^`]+""",
            RegexOption.IGNORE_CASE
        )
    }
}

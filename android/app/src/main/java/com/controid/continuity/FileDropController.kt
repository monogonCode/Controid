package com.controid.continuity

import android.app.DownloadManager
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.app.NotificationCompat
import androidx.core.content.FileProvider
import com.controid.R
import com.controid.protocol.Frame
import com.controid.protocol.Multiplexer
import com.controid.protocol.ProtocolConstants
import com.controid.service.EcosystemStateHub
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.charset.CharacterCodingException
import java.nio.charset.CodingErrorAction
import java.nio.charset.StandardCharsets
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONObject

class FileDropController(
    private val context: Context,
    private val scope: CoroutineScope,
    private val multiplexerProvider: () -> Multiplexer?
) {
    private data class StartMeta(
        val name: String,
        val mime: String,
        val size: Long,
        val initialOffset: Int
    )

    private class InboundTransfer(
        val streamId: Int,
        val fileName: String,
        val mime: String,
        val expectedSize: Long,
        val partFile: File,
        val output: BufferedOutputStream
    ) {
        val lock = Any()
        var written: Long = 0L
        var lastProgressUpdateNs: Long = 0L
        var closed: Boolean = false
    }

    private data class PreparedOutboundFile(
        val displayName: String,
        val mime: String,
        val size: Long,
        val tempSpoolFile: File?
    )

    private val cacheRootDir: File by lazy {
        File(context.cacheDir, "file_drop").apply { mkdirs() }
    }
    private val activeInbound = ConcurrentHashMap<Int, InboundTransfer>()
    private val committingFiles = ConcurrentHashMap.newKeySet<File>()
    private val outboundJobs = ConcurrentHashMap.newKeySet<Job>()
    private val sendMutex = Mutex()
    private val nextStreamId = AtomicInteger(STREAM_ID_MIN)
    private val notificationIds = AtomicInteger(NOTIFICATION_BASE_ID)

    init {
        cleanupOrphanedCacheFiles()
    }

    suspend fun handleIncomingFrame(frame: Frame, multiplexer: Multiplexer) {
        try {
            if (frame.channelId != ProtocolConstants.CHANNEL_FILE_DROP) return
            val sid = frame.streamId.toInt() and 0xFFFF
            val flags = frame.flags.toInt()
            val isStart = (flags and ProtocolConstants.FLAG_START.toInt()) != 0
            val isEnd = (flags and ProtocolConstants.FLAG_END.toInt()) != 0
            val isAbort = (flags and ProtocolConstants.FLAG_ABORT.toInt()) != 0

            if (isAbort) {
                val removed = activeInbound.remove(sid)
                if (removed != null) {
                    closeAndDeleteTransfer(removed)
                    publishTransferStatus("Transferencia cancelada: ${removed.fileName}")
                }
                return
            }

            if (isStart) {
                handleInboundStart(sid, frame, isEnd, multiplexer)
                return
            }

            val transfer = activeInbound[sid] ?: return
            handleInboundChunk(sid, transfer, frame, isEnd, multiplexer)
        } finally {
            multiplexer.recycle(frame)
        }
    }

    fun abortStream(streamId: Int) {
        val sid = streamId and 0xFFFF
        val removed = activeInbound.remove(sid) ?: return
        closeAndDeleteTransfer(removed)
        publishTransferStatus("Transferencia abortada: ${removed.fileName}")
    }

    fun reset() {
        val keys = activeInbound.keys.toList()
        for (sid in keys) {
            activeInbound.remove(sid)?.let { closeAndDeleteTransfer(it) }
        }
        val jobs = outboundJobs.toList()
        for (job in jobs) {
            job.cancel()
        }
        cleanupOrphanedCacheFiles()
    }

    fun sendFileUris(uris: List<Uri>) {
        if (uris.isEmpty()) return
        if (multiplexerProvider() == null) {
            publishTransferStatus("Sin conexión activa con el PC")
            return
        }

        lateinit var job: Job
        job = scope.launch(Dispatchers.IO) {
            try {
                sendMutex.withLock {
                    sendFileUrisLocked(uris)
                }
            } finally {
                outboundJobs.remove(job)
            }
        }
        outboundJobs.add(job)
    }

    private fun handleInboundStart(
        sid: Int,
        frame: Frame,
        isEnd: Boolean,
        multiplexer: Multiplexer
    ) {
        activeInbound.remove(sid)?.let { closeAndDeleteTransfer(it) }

        val meta = parseStartMeta(frame.payload, frame.payloadLength)
        if (meta == null) {
            sendAbortFrame(multiplexer, frame.streamId)
            publishTransferStatus("Error al recibir archivo: metadatos inválidos")
            return
        }

        if (!cacheRootDir.exists()) {
            cacheRootDir.mkdirs()
        }
        val partFile = File(cacheRootDir, "drop_${System.nanoTime()}_${sid}.part")
        val output = try {
            BufferedOutputStream(FileOutputStream(partFile), IO_BUFFER_BYTES)
        } catch (e: IOException) {
            Log.w(TAG, "Failed creating temp file for inbound drop: ${e.message}")
            runCatching { partFile.delete() }
            sendAbortFrame(multiplexer, frame.streamId)
            publishTransferStatus("Error de almacenamiento al recibir ${meta.name}")
            return
        }

        val transfer = InboundTransfer(
            streamId = sid,
            fileName = meta.name,
            mime = meta.mime,
            expectedSize = meta.size,
            partFile = partFile,
            output = output
        )

        val initialLen = frame.payloadLength - meta.initialOffset
        var failedMessage: String? = null
        var readyToCommit = false

        synchronized(transfer.lock) {
            try {
                if (initialLen > 0) {
                    if (initialLen.toLong() > transfer.expectedSize ||
                        initialLen.toLong() > MAX_FILE_DROP_BYTES
                    ) {
                        failedMessage = "Archivo excede tamaño declarado: ${transfer.fileName}"
                    } else {
                        transfer.output.write(frame.payload, meta.initialOffset, initialLen)
                        transfer.written += initialLen.toLong()
                    }
                }

                if (failedMessage == null) {
                    if (isEnd) {
                        transfer.output.flush()
                        transfer.output.close()
                        transfer.closed = true
                        if (transfer.written != transfer.expectedSize) {
                            failedMessage = "Archivo incompleto: ${transfer.fileName}"
                        } else {
                            readyToCommit = true
                        }
                    } else {
                        transfer.lastProgressUpdateNs = System.nanoTime()
                        activeInbound[sid] = transfer
                    }
                }
            } catch (e: IOException) {
                failedMessage = "Error de escritura: ${e.message ?: transfer.fileName}"
            }
        }

        if (failedMessage != null) {
            closeAndDeleteTransfer(transfer)
            sendAbortFrame(multiplexer, frame.streamId)
            publishTransferStatus(failedMessage)
            return
        }

        if (readyToCommit) {
            scheduleCommit(transfer)
        } else {
            publishTransferStatus("Recibiendo ${transfer.fileName}…")
        }
    }

    private fun handleInboundChunk(
        sid: Int,
        transfer: InboundTransfer,
        frame: Frame,
        isEnd: Boolean,
        multiplexer: Multiplexer
    ) {
        var failedMessage: String? = null
        var readyToCommit = false
        var progressPct: Int? = null

        synchronized(transfer.lock) {
            if (transfer.closed) return
            val chunkLen = frame.payloadLength
            val nextWritten = transfer.written + chunkLen.toLong()

            if (nextWritten > transfer.expectedSize || nextWritten > MAX_FILE_DROP_BYTES) {
                failedMessage = "Archivo excede límite permitido: ${transfer.fileName}"
            } else {
                try {
                    if (chunkLen > 0) {
                        transfer.output.write(frame.payload, 0, chunkLen)
                        transfer.written = nextWritten
                    }
                    if (isEnd) {
                        activeInbound.remove(sid, transfer)
                        transfer.output.flush()
                        transfer.output.close()
                        transfer.closed = true
                        if (transfer.written != transfer.expectedSize) {
                            failedMessage = "Archivo incompleto: ${transfer.fileName}"
                        } else {
                            readyToCommit = true
                        }
                    } else {
                        val now = System.nanoTime()
                        if (now - transfer.lastProgressUpdateNs >= PROGRESS_UPDATE_INTERVAL_NS) {
                            transfer.lastProgressUpdateNs = now
                            progressPct = computePercent(transfer.written, transfer.expectedSize)
                        }
                    }
                } catch (e: IOException) {
                    failedMessage = "Error de escritura: ${e.message ?: transfer.fileName}"
                }
            }
        }

        if (failedMessage != null) {
            activeInbound.remove(sid, transfer)
            closeAndDeleteTransfer(transfer)
            sendAbortFrame(multiplexer, frame.streamId)
            publishTransferStatus(failedMessage)
            return
        }

        if (readyToCommit) {
            scheduleCommit(transfer)
        } else if (progressPct != null) {
            publishTransferStatus("Recibiendo ${transfer.fileName} ($progressPct%)")
        }
    }

    private fun scheduleCommit(transfer: InboundTransfer) {
        committingFiles.add(transfer.partFile)
        publishTransferStatus("Guardando ${transfer.fileName}…")
        scope.launch(Dispatchers.IO) {
            try {
                commitToDownloads(transfer)
            } finally {
                committingFiles.remove(transfer.partFile)
                runCatching { transfer.partFile.delete() }
            }
        }
    }

    private fun commitToDownloads(transfer: InboundTransfer) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                commitViaMediaStore(transfer)
            } else {
                commitLegacyDownloads(transfer)
            }
        } catch (t: Throwable) {
            Log.w(TAG, "Failed saving received file ${transfer.fileName}: ${t.message}")
            publishTransferStatus("Error al guardar ${transfer.fileName}")
        }
    }

    private fun commitViaMediaStore(transfer: InboundTransfer) {
        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, transfer.fileName)
            put(MediaStore.Downloads.MIME_TYPE, transfer.mime)
            put(
                MediaStore.Downloads.RELATIVE_PATH,
                "${Environment.DIRECTORY_DOWNLOADS}/$DOWNLOADS_SUBDIR"
            )
            put(MediaStore.Downloads.IS_PENDING, 1)
        }

        val itemUri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw IOException("MediaStore.Downloads insert returned null")

        try {
            val outStream = resolver.openOutputStream(itemUri)
                ?: throw IOException("Unable to open MediaStore output stream")
            outStream.use { dst ->
                FileInputStream(transfer.partFile).use { src ->
                    copyStreamBuffered(src, dst)
                }
                dst.flush()
            }

            val doneValues = ContentValues().apply {
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            resolver.update(itemUri, doneValues, null, null)
        } catch (t: Throwable) {
            runCatching { resolver.delete(itemUri, null, null) }
            throw t
        }

        val finalName = queryDisplayName(itemUri) ?: transfer.fileName
        val viewIntent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(itemUri, transfer.mime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        postFileReceivedNotification(finalName, transfer.expectedSize, viewIntent)
        publishTransferStatus("Recibido en Descargas/$DOWNLOADS_SUBDIR: $finalName")
    }

    @Suppress("DEPRECATION")
    private fun commitLegacyDownloads(transfer: InboundTransfer) {
        val publicDownloads = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        val candidateDirs = listOfNotNull(
            File(publicDownloads, DOWNLOADS_SUBDIR),
            context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)?.let { File(it, DOWNLOADS_SUBDIR) }
        )

        var savedFile: File? = null
        var lastError: Throwable? = null
        for (dir in candidateDirs) {
            try {
                if (!dir.exists() && !dir.mkdirs() && !dir.isDirectory) {
                    continue
                }
                val dest = deduplicateFile(dir, transfer.fileName)
                FileOutputStream(dest).use { dst ->
                    FileInputStream(transfer.partFile).use { src ->
                        copyStreamBuffered(src, dst)
                    }
                    dst.flush()
                }
                savedFile = dest
                break
            } catch (t: Throwable) {
                lastError = t
            }
        }

        val destFile = savedFile ?: throw (lastError ?: IOException("No writable Downloads directory"))
        val providerUri = runCatching {
            FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", destFile)
        }.getOrNull()

        val clickIntent = if (providerUri != null) {
            Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(providerUri, transfer.mime)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        } else {
            Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        }
        postFileReceivedNotification(destFile.name, transfer.expectedSize, clickIntent)
        publishTransferStatus("Recibido en Descargas/$DOWNLOADS_SUBDIR: ${destFile.name}")
    }

    private suspend fun sendFileUrisLocked(uris: List<Uri>) {
        var sentCount = 0
        val totalCount = uris.size
        var lastFileName = DEFAULT_FILENAME

        for ((index, uri) in uris.withIndex()) {
            val mux = multiplexerProvider()
            if (mux == null) {
                publishTransferStatus("Sin conexión activa con el PC")
                return
            }

            val prepared = try {
                prepareOutboundFile(uri)
            } catch (e: CancellationException) {
                throw e
            } catch (t: Throwable) {
                publishTransferStatus("Error leyendo archivo: ${t.message ?: t.javaClass.simpleName}")
                continue
            }

            lastFileName = prepared.displayName
            if (prepared.size > MAX_FILE_DROP_BYTES) {
                runCatching { prepared.tempSpoolFile?.delete() }
                publishTransferStatus("Archivo > 512 MiB: ${prepared.displayName}")
                continue
            }

            val prefix = if (totalCount > 1) "[${index + 1}/$totalCount] " else ""
            publishTransferStatus("${prefix}Enviando ${prepared.displayName}…")

            val sid = allocateStreamId().toShort()
            var startSent = false
            try {
                val metaJson = JSONObject()
                    .put("name", prepared.displayName)
                    .put("mime", prepared.mime)
                    .put("size", prepared.size)
                    .toString()
                    .toByteArray(StandardCharsets.UTF_8)

                if (metaJson.size > ProtocolConstants.MAX_PAYLOAD_SIZE - 2) {
                    throw IOException("Metadata exceeds frame payload limit")
                }

                val rawInput = if (prepared.tempSpoolFile != null) {
                    FileInputStream(prepared.tempSpoolFile)
                } else {
                    context.contentResolver.openInputStream(uri)
                        ?: throw IOException("No se pudo abrir ${prepared.displayName}")
                }

                BufferedInputStream(rawInput, IO_BUFFER_BYTES).use { input ->
                    val maxInitial = ProtocolConstants.MAX_PAYLOAD_SIZE - 2 - metaJson.size
                    val initialBytesLen = minOf(maxInitial.toLong(), prepared.size).toInt()
                    val startPayload = ByteArray(2 + metaJson.size + initialBytesLen)
                    startPayload[0] = ((metaJson.size ushr 8) and 0xFF).toByte()
                    startPayload[1] = (metaJson.size and 0xFF).toByte()
                    System.arraycopy(metaJson, 0, startPayload, 2, metaJson.size)
                    if (initialBytesLen > 0) {
                        readExact(input, startPayload, 2 + metaJson.size, initialBytesLen)
                    }

                    var sentBytes = initialBytesLen.toLong()
                    val isSingleFrame = sentBytes == prepared.size
                    val startFlags = if (isSingleFrame) {
                        (ProtocolConstants.FLAG_START.toInt() or ProtocolConstants.FLAG_END.toInt()).toShort()
                    } else {
                        ProtocolConstants.FLAG_START
                    }

                    mux.sendFrame(
                        Frame(
                            channelId = ProtocolConstants.CHANNEL_FILE_DROP,
                            streamId = sid,
                            flags = startFlags,
                            sequenceNumber = 0,
                            payload = startPayload
                        ),
                        highPriority = false
                    )
                    startSent = true

                    var seq = 1
                    var lastProgressNs = System.nanoTime()
                    while (sentBytes < prepared.size) {
                        val remaining = prepared.size - sentBytes
                        val chunkLen = minOf(ProtocolConstants.MAX_PAYLOAD_SIZE.toLong(), remaining).toInt()
                        val chunk = ByteArray(chunkLen)
                        readExact(input, chunk, 0, chunkLen)
                        sentBytes += chunkLen.toLong()

                        val isEnd = sentBytes == prepared.size
                        val flags = if (isEnd) ProtocolConstants.FLAG_END else 0.toShort()
                        mux.sendFrame(
                            Frame(
                                channelId = ProtocolConstants.CHANNEL_FILE_DROP,
                                streamId = sid,
                                flags = flags,
                                sequenceNumber = seq++,
                                payload = chunk
                            ),
                            highPriority = false
                        )

                        if (!isEnd) {
                            val now = System.nanoTime()
                            if (now - lastProgressNs >= PROGRESS_UPDATE_INTERVAL_NS) {
                                lastProgressNs = now
                                val pct = computePercent(sentBytes, prepared.size)
                                publishTransferStatus("${prefix}Enviando ${prepared.displayName} ($pct%)")
                            }
                        }
                    }
                }
                sentCount++
            } catch (e: CancellationException) {
                if (startSent) {
                    sendAbortFrame(mux, sid)
                }
                publishTransferStatus("Envío cancelado: ${prepared.displayName}")
                throw e
            } catch (t: Throwable) {
                if (startSent) {
                    sendAbortFrame(mux, sid)
                }
                publishTransferStatus(
                    "Error enviando ${prepared.displayName}: ${t.message ?: t.javaClass.simpleName}"
                )
            } finally {
                runCatching { prepared.tempSpoolFile?.delete() }
            }
        }

        if (sentCount > 0) {
            val doneMsg = if (totalCount == 1) {
                "Enviado al PC: $lastFileName"
            } else {
                "Enviados $sentCount/$totalCount archivos al PC"
            }
            publishTransferStatus(doneMsg)
        }
    }

    private fun prepareOutboundFile(uri: Uri): PreparedOutboundFile {
        var rawName: String? = null
        var queriedSize = -1L

        context.contentResolver.query(
            uri,
            arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
            null,
            null,
            null
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (nameIdx >= 0 && !cursor.isNull(nameIdx)) {
                    rawName = cursor.getString(nameIdx)
                }
                val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                    queriedSize = cursor.getLong(sizeIdx)
                }
            }
        }

        if (rawName.isNullOrBlank()) {
            rawName = uri.lastPathSegment
        }
        var displayName = sanitizeFileName(rawName)
        val resolvedMime = resolveMimeType(uri, displayName)
        if (displayName == DEFAULT_FILENAME && resolvedMime != DEFAULT_MIME) {
            val ext = MimeTypeMap.getSingleton().getExtensionFromMimeType(resolvedMime)
            if (!ext.isNullOrBlank()) {
                displayName = "archivo.$ext"
            }
        }

        if (queriedSize >= 0L) {
            return PreparedOutboundFile(
                displayName = displayName,
                mime = resolvedMime,
                size = queriedSize,
                tempSpoolFile = null
            )
        }

        if (!cacheRootDir.exists()) {
            cacheRootDir.mkdirs()
        }
        val spoolFile = File(cacheRootDir, "out_${System.nanoTime()}.tmp")
        var total = 0L
        try {
            val input = context.contentResolver.openInputStream(uri)
                ?: throw IOException("No se pudo leer $displayName")
            input.use { src ->
                BufferedOutputStream(FileOutputStream(spoolFile), IO_BUFFER_BYTES).use { dst ->
                    val buf = ByteArray(IO_BUFFER_BYTES)
                    while (true) {
                        val read = src.read(buf)
                        if (read < 0) break
                        if (read == 0) continue
                        total += read.toLong()
                        if (total > MAX_FILE_DROP_BYTES) {
                            throw IOException("Supera el límite de 512 MiB")
                        }
                        dst.write(buf, 0, read)
                    }
                    dst.flush()
                }
            }
            return PreparedOutboundFile(
                displayName = displayName,
                mime = resolvedMime,
                size = total,
                tempSpoolFile = spoolFile
            )
        } catch (t: Throwable) {
            runCatching { spoolFile.delete() }
            throw t
        }
    }

    private fun parseStartMeta(payload: ByteArray, payloadLength: Int): StartMeta? {
        if (payloadLength < 2 || payloadLength > payload.size) return null
        val metaLen = ((payload[0].toInt() and 0xFF) shl 8) or (payload[1].toInt() and 0xFF)
        if (metaLen <= 0 || 2 + metaLen > payloadLength) return null

        val decoder = StandardCharsets.UTF_8.newDecoder()
            .onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT)
        val jsonStr = try {
            decoder.decode(ByteBuffer.wrap(payload, 2, metaLen)).toString()
        } catch (_: CharacterCodingException) {
            return null
        }

        val obj = runCatching { JSONObject(jsonStr) }.getOrNull() ?: return null
        if (!obj.has("size") || obj.isNull("size")) return null
        val rawSize = obj.opt("size")
        val size = when (rawSize) {
            is Int -> rawSize.toLong()
            is Long -> rawSize
            is Number -> {
                val asLong = rawSize.toLong()
                if (rawSize.toDouble() == asLong.toDouble()) asLong else -1L
            }
            else -> -1L
        }
        if (size < 0L || size > MAX_FILE_DROP_BYTES) return null

        val rawName = if (obj.has("name") && !obj.isNull("name")) obj.optString("name", "") else ""
        val sanitizedName = sanitizeFileName(rawName)
        val rawMime = if (obj.has("mime") && !obj.isNull("mime")) obj.optString("mime", "") else ""
        val mime = normalizeMime(rawMime, sanitizedName)

        return StartMeta(
            name = sanitizedName,
            mime = mime,
            size = size,
            initialOffset = 2 + metaLen
        )
    }

    private fun postFileReceivedNotification(
        fileName: String,
        sizeBytes: Long,
        clickIntent: Intent
    ) {
        ensureNotificationChannel()
        val notifId = notificationIds.incrementAndGet()
        val contentPi = PendingIntent.getActivity(
            context,
            notifId,
            clickIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val notification = NotificationCompat.Builder(context, NOTIFICATION_CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_stat_controid)
            .setContentTitle("Archivo recibido desde PC")
            .setContentText("$fileName (${formatCompactSize(sizeBytes)})")
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setCategory(NotificationCompat.CATEGORY_STATUS)
            .setAutoCancel(true)
            .setContentIntent(contentPi)
            .build()

        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        runCatching { nm?.notify(notifId, notification) }
    }

    private fun ensureNotificationChannel() {
        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (nm.getNotificationChannel(NOTIFICATION_CHANNEL_ID) != null) return
        val channel = NotificationChannel(
            NOTIFICATION_CHANNEL_ID,
            "Controid File Drop",
            NotificationManager.IMPORTANCE_HIGH
        ).apply {
            description = "Archivos recibidos desde tu PC Linux"
        }
        nm.createNotificationChannel(channel)
    }

    private fun queryDisplayName(uri: Uri): String? {
        return runCatching {
            context.contentResolver.query(
                uri,
                arrayOf(MediaStore.Downloads.DISPLAY_NAME),
                null,
                null,
                null
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val idx = cursor.getColumnIndex(MediaStore.Downloads.DISPLAY_NAME)
                    if (idx >= 0 && !cursor.isNull(idx)) cursor.getString(idx) else null
                } else {
                    null
                }
            }
        }.getOrNull()
    }

    private fun resolveMimeType(uri: Uri, fileName: String): String {
        val fromResolver = runCatching { context.contentResolver.getType(uri) }.getOrNull()
        return normalizeMime(fromResolver, fileName)
    }

    private fun normalizeMime(rawMime: String?, fileName: String): String {
        val clean = rawMime?.substringBefore(';')?.trim()?.lowercase(Locale.ROOT).orEmpty()
        if (clean.isNotEmpty() && clean != "*/*" && clean.toByteArray(StandardCharsets.UTF_8).size <= 255) {
            return clean
        }
        val ext = fileName.substringAfterLast('.', "").lowercase(Locale.ROOT)
        if (ext.isNotEmpty() && ext != fileName.lowercase(Locale.ROOT)) {
            val fromExt = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
            if (!fromExt.isNullOrBlank()) {
                return fromExt
            }
        }
        return DEFAULT_MIME
    }

    private fun deduplicateFile(dir: File, fileName: String): File {
        var candidate = File(dir, fileName)
        if (!candidate.exists()) return candidate

        val dotIdx = fileName.lastIndexOf('.')
        val stem = if (dotIdx > 0) fileName.substring(0, dotIdx) else fileName
        val ext = if (dotIdx > 0) fileName.substring(dotIdx) else ""
        var counter = 1
        while (counter < 10_000) {
            val suffix = " ($counter)"
            val maxStem = (MAX_FILENAME_CHARS - ext.length - suffix.length).coerceAtLeast(1)
            candidate = File(dir, stem.take(maxStem) + suffix + ext)
            if (!candidate.exists()) return candidate
            counter++
        }
        return File(dir, "${System.currentTimeMillis()}_$fileName")
    }

    private fun closeAndDeleteTransfer(transfer: InboundTransfer) {
        synchronized(transfer.lock) {
            transfer.closed = true
            runCatching { transfer.output.close() }
        }
        runCatching { transfer.partFile.delete() }
    }

    private fun cleanupOrphanedCacheFiles() {
        runCatching {
            if (!cacheRootDir.exists()) return
            cacheRootDir.listFiles()?.forEach { file ->
                if (file.isFile && !committingFiles.contains(file)) {
                    file.delete()
                }
            }
        }
    }

    private fun sendAbortFrame(mux: Multiplexer, sid: Short) {
        mux.trySendUrgent(
            Frame(
                channelId = ProtocolConstants.CHANNEL_FILE_DROP,
                streamId = sid,
                flags = (ProtocolConstants.FLAG_ABORT.toInt() or
                    ProtocolConstants.FLAG_URGENT.toInt()).toShort(),
                sequenceNumber = 0,
                payload = Frame.EMPTY_PAYLOAD,
                payloadLength = 0
            )
        )
    }

    private fun publishTransferStatus(message: String) {
        EcosystemStateHub.update { it.copy(fileTransferStatus = message) }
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

    private fun readExact(input: InputStream, dst: ByteArray, offset: Int, length: Int) {
        var total = 0
        while (total < length) {
            val read = input.read(dst, offset + total, length - total)
            if (read < 0) {
                throw IOException("EOF inesperado al leer archivo ($total/$length)")
            }
            total += read
        }
    }

    private fun copyStreamBuffered(src: InputStream, dst: OutputStream) {
        val buf = ByteArray(IO_BUFFER_BYTES)
        while (true) {
            val read = src.read(buf)
            if (read < 0) break
            if (read > 0) {
                dst.write(buf, 0, read)
            }
        }
    }

    private fun computePercent(done: Long, total: Long): Int {
        if (total <= 0L) return 100
        return ((done * 100L) / total).toInt().coerceIn(0, 100)
    }

    private fun formatCompactSize(bytes: Long): String = when {
        bytes < 1024L -> "$bytes B"
        bytes < 1024L * 1024L -> "%.1f KB".format(Locale.US, bytes / 1024.0)
        else -> "%.1f MB".format(Locale.US, bytes / (1024.0 * 1024.0))
    }

    companion object {
        private const val TAG = "FileDropController"

        const val MAX_FILE_DROP_BYTES: Long = 536_870_912L
        private const val STREAM_ID_MIN = 0x1001
        private const val STREAM_ID_MAX = 0x3FFE
        private const val MAX_FILENAME_CHARS = 180
        private const val DEFAULT_FILENAME = "archivo.bin"
        private const val DEFAULT_MIME = "application/octet-stream"
        private const val IO_BUFFER_BYTES = 64 * 1024
        private const val PROGRESS_UPDATE_INTERVAL_NS = 200_000_000L

        private const val NOTIFICATION_CHANNEL_ID = "controid_file_drop"
        private const val NOTIFICATION_BASE_ID = 2300
        private const val DOWNLOADS_SUBDIR = "Controid"

        fun sanitizeFileName(raw: String?): String {
            if (raw.isNullOrBlank()) return DEFAULT_FILENAME
            val base = raw.substringAfterLast('/').substringAfterLast('\\')
            val cleaned = buildString(base.length) {
                for (ch in base) {
                    val code = ch.code
                    if (code < 0x20 || code == 0x7F || ch == '/' || ch == '\\' || ch == '\u0000') {
                        continue
                    }
                    append(ch)
                }
            }.replace("..", "_").trim().trim('.')

            if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
                return DEFAULT_FILENAME
            }
            if (cleaned.length <= MAX_FILENAME_CHARS) {
                return cleaned
            }
            val dotIdx = cleaned.lastIndexOf('.')
            if (dotIdx in 1 until cleaned.length - 1) {
                val ext = cleaned.substring(dotIdx)
                if (ext.length <= 24) {
                    val stemMax = (MAX_FILENAME_CHARS - ext.length).coerceAtLeast(1)
                    return cleaned.substring(0, stemMax) + ext
                }
            }
            return cleaned.take(MAX_FILENAME_CHARS)
        }
    }
}

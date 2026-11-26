package com.controid.protocol

import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicInteger

class ProtocolException(message: String, cause: Throwable? = null) : IOException(message, cause)

class BufferPool(
    val bufferSize: Int = ProtocolConstants.MAX_PAYLOAD_SIZE,
    private val maxPooled: Int = 64
) {
    private val byteArrays = ConcurrentLinkedQueue<ByteArray>()
    private val arrayCount = AtomicInteger(0)

    private val byteBuffers = ConcurrentLinkedQueue<ByteBuffer>()
    private val bufferCount = AtomicInteger(0)

    fun acquire(minSize: Int = bufferSize): ByteArray {
        if (minSize == 0) return Frame.EMPTY_PAYLOAD
        if (minSize < 0 || minSize > bufferSize) {
            throw ProtocolException("Requested buffer size $minSize exceeds pool limit $bufferSize")
        }
        val pooled = byteArrays.poll()
        if (pooled != null) {
            arrayCount.decrementAndGet()
            return pooled
        }
        return ByteArray(bufferSize)
    }

    fun release(buffer: ByteArray) {
        if (buffer.size != bufferSize) return
        while (true) {
            val current = arrayCount.get()
            if (current >= maxPooled) return
            if (arrayCount.compareAndSet(current, current + 1)) {
                byteArrays.offer(buffer)
                return
            }
        }
    }

    fun acquireByteBuffer(): ByteBuffer {
        val pooled = byteBuffers.poll()
        if (pooled != null) {
            bufferCount.decrementAndGet()
            pooled.clear()
            return pooled
        }
        return ByteBuffer.allocate(bufferSize).order(ByteOrder.BIG_ENDIAN)
    }

    fun releaseByteBuffer(buffer: ByteBuffer) {
        if (buffer.capacity() != bufferSize) return
        while (true) {
            val current = bufferCount.get()
            if (current >= maxPooled) return
            if (bufferCount.compareAndSet(current, current + 1)) {
                buffer.clear()
                byteBuffers.offer(buffer)
                return
            }
        }
    }
}

class ProtocolCodec(
    val pool: BufferPool = BufferPool()
) {
    @Volatile
    private var sessionCipher: SessionCipher? = null

    // Reader-only scratch buffers (disjoint from writer scratch buffers).
    private val readHeaderBytes = ByteArray(ProtocolConstants.HEADER_SIZE)
    private val readHeaderBuf = ByteBuffer.wrap(readHeaderBytes).order(ByteOrder.BIG_ENDIAN)
    private val encryptedReadHeader = ByteArray(SessionCrypto.RECORD_HEADER_SIZE)
    private val encryptedReadBuf = ByteArray(SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN)
    private val encryptedPlaintextBuf = ByteArray(SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN)
    private val encryptedPlaintextByteBuf =
        ByteBuffer.wrap(encryptedPlaintextBuf).order(ByteOrder.BIG_ENDIAN)

    // Writer-only scratch buffers (disjoint from reader scratch buffers).
    private val writeFrameBytes = ByteArray(ProtocolConstants.MAX_FRAME_SIZE)
    private val writeFrameBuf = ByteBuffer.wrap(writeFrameBytes).order(ByteOrder.BIG_ENDIAN)
    private val encryptedWriteBuf = ByteArray(SessionCrypto.MAX_ENCRYPTED_RECORD_SIZE)

    fun enableEncryption(cipher: SessionCipher) {
        sessionCipher = cipher
    }

    fun isEncrypted(): Boolean = sessionCipher != null

    fun readFrame(input: InputStream, usePool: Boolean = true): Frame {
        val cipher = sessionCipher
        if (cipher != null) {
            return readEncryptedFrame(input, cipher, usePool)
        }

        readFully(input, readHeaderBytes, 0, ProtocolConstants.HEADER_SIZE)

        val magic = readHeaderBytes[0]
        if (magic != ProtocolConstants.MAGIC_BYTE) {
            throw ProtocolException("Invalid magic byte: 0x%02x".format(magic.toInt() and 0xFF))
        }

        val payloadLen = readHeaderBuf.getShort(6).toInt() and 0xFFFF
        if (payloadLen > ProtocolConstants.MAX_PAYLOAD_SIZE) {
            throw ProtocolException(
                "Payload length $payloadLen exceeds max ${ProtocolConstants.MAX_PAYLOAD_SIZE}"
            )
        }

        val channelId = readHeaderBytes[1]
        val streamId = readHeaderBuf.getShort(2)
        val flags = readHeaderBuf.getShort(4)
        val sequenceNumber = readHeaderBuf.getInt(8)

        if (payloadLen == 0) {
            return Frame(channelId, streamId, flags, sequenceNumber, Frame.EMPTY_PAYLOAD, 0)
        }

        val payload = if (usePool) pool.acquire(payloadLen) else ByteArray(payloadLen)
        try {
            readFully(input, payload, 0, payloadLen)
        } catch (e: IOException) {
            if (usePool) pool.release(payload)
            throw e
        }

        return Frame(channelId, streamId, flags, sequenceNumber, payload, payloadLen)
    }

    private fun readEncryptedFrame(
        input: InputStream,
        cipher: SessionCipher,
        usePool: Boolean
    ): Frame {
        readFully(input, encryptedReadHeader, 0, SessionCrypto.RECORD_HEADER_SIZE)

        val magic = encryptedReadHeader[0]
        if (magic != ProtocolConstants.ENCRYPTED_MAGIC_BYTE) {
            throw ProtocolException(
                "Invalid encrypted record magic byte: 0x%02x".format(magic.toInt() and 0xFF)
            )
        }

        val ctLen = ((encryptedReadHeader[1].toInt() and 0xFF) shl 8) or
            (encryptedReadHeader[2].toInt() and 0xFF)
        if (ctLen < SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN ||
            ctLen > SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN
        ) {
            throw ProtocolException(
                "Encrypted record length $ctLen out of bounds " +
                    "(${SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN}..${SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN})"
            )
        }

        readFully(input, encryptedReadBuf, 0, ctLen)
        val plaintextLen = cipher.decryptRecord(
            ciphertextAndTag = encryptedReadBuf,
            ctOffset = 0,
            ctLen = ctLen,
            outPlaintext = encryptedPlaintextBuf,
            outOffset = 0
        )
        return parsePlaintextFrame(
            bytes = encryptedPlaintextBuf,
            bb = encryptedPlaintextByteBuf,
            offset = 0,
            length = plaintextLen,
            usePool = usePool,
            requireExactLength = true
        )
    }

    fun writeFrame(output: OutputStream, frame: Frame) {
        val len = frame.payloadLength
        if (len < 0 || len > ProtocolConstants.MAX_PAYLOAD_SIZE || len > frame.payload.size) {
            throw ProtocolException("Invalid frame payload length: $len")
        }

        writeFrameBuf.clear()
        writePlaintextHeader(writeFrameBuf, frame, len)
        if (len > 0) {
            System.arraycopy(frame.payload, 0, writeFrameBytes, ProtocolConstants.HEADER_SIZE, len)
        }
        val frameLen = ProtocolConstants.HEADER_SIZE + len

        val cipher = sessionCipher
        if (cipher == null) {
            output.write(writeFrameBytes, 0, frameLen)
        } else {
            val recordLen = cipher.encryptRecord(
                plaintext = writeFrameBytes,
                plaintextOffset = 0,
                plaintextLen = frameLen,
                outRecord = encryptedWriteBuf,
                outOffset = 0
            )
            output.write(encryptedWriteBuf, 0, recordLen)
        }
    }

    /**
     * Encodes [frame] to wire bytes: v1 cleartext (`0xAA`) before encryption is enabled, or an
     * encrypted `0xAB` record once [enableEncryption] has been called.
     */
    fun encodeFrame(frame: Frame): ByteArray {
        val len = frame.payloadLength
        if (len < 0 || len > ProtocolConstants.MAX_PAYLOAD_SIZE || len > frame.payload.size) {
            throw ProtocolException("Invalid frame payload length: $len")
        }
        val plaintextLen = ProtocolConstants.HEADER_SIZE + len
        val plaintext = ByteArray(plaintextLen)
        val bb = ByteBuffer.wrap(plaintext).order(ByteOrder.BIG_ENDIAN)
        writePlaintextHeader(bb, frame, len)
        if (len > 0) {
            System.arraycopy(frame.payload, 0, plaintext, ProtocolConstants.HEADER_SIZE, len)
        }

        val cipher = sessionCipher ?: return plaintext
        val record = ByteArray(SessionCrypto.RECORD_HEADER_SIZE + plaintextLen + ProtocolConstants.GCM_TAG_SIZE)
        val recordLen = cipher.encryptRecord(
            plaintext = plaintext,
            plaintextOffset = 0,
            plaintextLen = plaintextLen,
            outRecord = record,
            outOffset = 0
        )
        return if (recordLen == record.size) record else record.copyOf(recordLen)
    }

    /**
     * Decodes a wire frame from [bytes]: v1 cleartext (`0xAA`) before encryption is enabled, or an
     * encrypted `0xAB` record once [enableEncryption] has been called.
     */
    fun decodeFrame(bytes: ByteArray, offset: Int = 0, length: Int = bytes.size): Frame {
        if (length < 0 || offset < 0 || offset + length > bytes.size) {
            throw ProtocolException("Invalid frame buffer bounds: offset=$offset, length=$length")
        }
        val cipher = sessionCipher
        if (cipher == null) {
            val bb = ByteBuffer.wrap(bytes, offset, length).order(ByteOrder.BIG_ENDIAN)
            return parsePlaintextFrame(
                bytes = bytes,
                bb = bb,
                offset = offset,
                length = length,
                usePool = false,
                requireExactLength = false
            )
        }

        if (length < SessionCrypto.RECORD_HEADER_SIZE + SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN) {
            throw ProtocolException("Truncated encrypted record: $length bytes")
        }
        if (bytes[offset] != ProtocolConstants.ENCRYPTED_MAGIC_BYTE) {
            throw ProtocolException(
                "Invalid encrypted record magic byte: 0x%02x".format(bytes[offset].toInt() and 0xFF)
            )
        }
        val ctLen = ((bytes[offset + 1].toInt() and 0xFF) shl 8) or
            (bytes[offset + 2].toInt() and 0xFF)
        if (ctLen < SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN ||
            ctLen > SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN
        ) {
            throw ProtocolException(
                "Encrypted record length $ctLen out of bounds " +
                    "(${SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN}..${SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN})"
            )
        }
        if (length < SessionCrypto.RECORD_HEADER_SIZE + ctLen) {
            throw ProtocolException("Truncated encrypted record payload: expected $ctLen bytes")
        }

        val ptBuf = ByteArray(ctLen)
        val ptLen = cipher.decryptRecord(
            ciphertextAndTag = bytes,
            ctOffset = offset + SessionCrypto.RECORD_HEADER_SIZE,
            ctLen = ctLen,
            outPlaintext = ptBuf,
            outOffset = 0
        )
        val ptBb = ByteBuffer.wrap(ptBuf, 0, ptLen).order(ByteOrder.BIG_ENDIAN)
        return parsePlaintextFrame(
            bytes = ptBuf,
            bb = ptBb,
            offset = 0,
            length = ptLen,
            usePool = false,
            requireExactLength = true
        )
    }

    private fun writePlaintextHeader(bb: ByteBuffer, frame: Frame, len: Int) {
        bb.put(ProtocolConstants.MAGIC_BYTE)
        bb.put(frame.channelId)
        bb.putShort(frame.streamId)
        bb.putShort(frame.flags)
        bb.putShort((len and 0xFFFF).toShort())
        bb.putInt(frame.sequenceNumber)
    }

    private fun parsePlaintextFrame(
        bytes: ByteArray,
        bb: ByteBuffer,
        offset: Int,
        length: Int,
        usePool: Boolean,
        requireExactLength: Boolean
    ): Frame {
        if (length < ProtocolConstants.HEADER_SIZE || offset < 0 || offset + length > bytes.size) {
            throw ProtocolException("Truncated frame header: $length bytes")
        }
        if (bytes[offset] != ProtocolConstants.MAGIC_BYTE) {
            throw ProtocolException(
                "Invalid magic byte: 0x%02x".format(bytes[offset].toInt() and 0xFF)
            )
        }
        val channelId = bytes[offset + 1]
        val streamId = bb.getShort(offset + 2)
        val flags = bb.getShort(offset + 4)
        val payloadLen = bb.getShort(offset + 6).toInt() and 0xFFFF
        if (payloadLen > ProtocolConstants.MAX_PAYLOAD_SIZE) {
            throw ProtocolException(
                "Payload length $payloadLen exceeds max ${ProtocolConstants.MAX_PAYLOAD_SIZE}"
            )
        }
        val expectedLen = ProtocolConstants.HEADER_SIZE + payloadLen
        if (if (requireExactLength) length != expectedLen else length < expectedLen) {
            throw ProtocolException(
                "Invalid frame payload length: expected $expectedLen total bytes, got $length"
            )
        }
        val seq = bb.getInt(offset + 8)
        val payload = if (payloadLen == 0) {
            Frame.EMPTY_PAYLOAD
        } else if (usePool) {
            pool.acquire(payloadLen).also { dst ->
                System.arraycopy(bytes, offset + ProtocolConstants.HEADER_SIZE, dst, 0, payloadLen)
            }
        } else {
            bytes.copyOfRange(
                offset + ProtocolConstants.HEADER_SIZE,
                offset + ProtocolConstants.HEADER_SIZE + payloadLen
            )
        }
        return Frame(channelId, streamId, flags, seq, payload, payloadLen)
    }

    fun recycle(frame: Frame) {
        if (frame.payload.isNotEmpty()) {
            pool.release(frame.payload)
        }
    }

    private fun readFully(input: InputStream, dst: ByteArray, offset: Int, length: Int) {
        var totalRead = 0
        while (totalRead < length) {
            val read = input.read(dst, offset + totalRead, length - totalRead)
            if (read < 0) {
                throw EOFException(
                    if (totalRead == 0) "Socket closed at frame boundary"
                    else "Unexpected EOF after $totalRead of $length bytes"
                )
            }
            totalRead += read
        }
    }
}

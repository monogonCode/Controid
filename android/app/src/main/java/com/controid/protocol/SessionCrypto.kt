package com.controid.protocol

import java.math.BigInteger
import java.security.GeneralSecurityException
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.MessageDigest
import java.security.SecureRandom
import java.security.interfaces.ECPrivateKey
import java.security.interfaces.ECPublicKey
import java.security.spec.ECFieldFp
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import javax.crypto.Cipher
import javax.crypto.KeyAgreement
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

data class SessionKeys(
    val c2sKey: ByteArray,
    val s2cKey: ByteArray,
    val c2sIv: ByteArray,
    val s2cIv: ByteArray,
    val serverVerifyMac: ByteArray
) {
    init {
        require(c2sKey.size == 32) { "c2sKey must be 32 bytes" }
        require(s2cKey.size == 32) { "s2cKey must be 32 bytes" }
        require(c2sIv.size == 12) { "c2sIv must be 12 bytes" }
        require(s2cIv.size == 12) { "s2cIv must be 12 bytes" }
        require(serverVerifyMac.size == 32) { "serverVerifyMac must be 32 bytes" }
    }

    override fun equals(other: Any?): Boolean =
        this === other || (other is SessionKeys &&
            c2sKey.contentEquals(other.c2sKey) &&
            s2cKey.contentEquals(other.s2cKey) &&
            c2sIv.contentEquals(other.c2sIv) &&
            s2cIv.contentEquals(other.s2cIv) &&
            serverVerifyMac.contentEquals(other.serverVerifyMac))

    override fun hashCode(): Int {
        var result = c2sKey.contentHashCode()
        result = 31 * result + s2cKey.contentHashCode()
        result = 31 * result + c2sIv.contentHashCode()
        result = 31 * result + s2cIv.contentHashCode()
        result = 31 * result + serverVerifyMac.contentHashCode()
        return result
    }
}

class EphemeralP256KeyPair private constructor(
    private val privateKey: ECPrivateKey,
    private val curveParams: ECParameterSpec,
    val publicKeyBytes: ByteArray
) {
    /**
     * Validates an uncompressed P-256 point (`0x04 || X(32 BE) || Y(32 BE)`) and returns the
     * normalized 32-byte raw X coordinate from ECDH key agreement.
     */
    fun computeSharedSecret(peerPublicKeyBytes: ByteArray): ByteArray {
        val peerPoint = decodeAndValidateUncompressedPoint(peerPublicKeyBytes, curveParams)
        return try {
            val keySpec = ECPublicKeySpec(peerPoint, curveParams)
            val peerPublicKey = KeyFactory.getInstance("EC").generatePublic(keySpec)
            val agreement = KeyAgreement.getInstance("ECDH")
            agreement.init(privateKey)
            agreement.doPhase(peerPublicKey, true)
            val rawSecret = agreement.generateSecret()
            try {
                bigIntToFixed32UnsignedBE(BigInteger(1, rawSecret))
            } finally {
                rawSecret.fill(0)
            }
        } catch (e: ProtocolException) {
            throw e
        } catch (e: GeneralSecurityException) {
            throw ProtocolException("ECDH P-256 key agreement failed", e)
        }
    }

    companion object {
        private const val UNCOMPRESSED_POINT_PREFIX: Byte = 0x04

        fun generate(secureRandom: SecureRandom = SecureRandom()): EphemeralP256KeyPair {
            val kpg = KeyPairGenerator.getInstance("EC")
            kpg.initialize(ECGenParameterSpec("secp256r1"), secureRandom)
            val kp = kpg.generateKeyPair()
            val ecPub = kp.public as ECPublicKey
            val ecPriv = kp.private as ECPrivateKey
            val point = ecPub.w
            val x = bigIntToFixed32UnsignedBE(point.affineX)
            val y = bigIntToFixed32UnsignedBE(point.affineY)
            val encoded = ByteArray(65).apply {
                this[0] = UNCOMPRESSED_POINT_PREFIX
                System.arraycopy(x, 0, this, 1, 32)
                System.arraycopy(y, 0, this, 33, 32)
            }
            return EphemeralP256KeyPair(ecPriv, ecPub.params, encoded)
        }

        private fun decodeAndValidateUncompressedPoint(
            bytes: ByteArray,
            params: ECParameterSpec
        ): ECPoint {
            if (bytes.size != 65 || bytes[0] != UNCOMPRESSED_POINT_PREFIX) {
                throw ProtocolException("Peer ephemeral P-256 key must be 65-byte uncompressed point")
            }
            val field = params.curve.field as? ECFieldFp
                ?: throw ProtocolException("Unsupported EC field type")
            val p = field.p
            val x = BigInteger(1, bytes.copyOfRange(1, 33))
            val y = BigInteger(1, bytes.copyOfRange(33, 65))
            if (x.signum() < 0 || x >= p || y.signum() < 0 || y >= p) {
                throw ProtocolException("Peer P-256 coordinates out of field range")
            }
            val lhs = y.multiply(y).mod(p)
            val rhs = x.multiply(x).mod(p)
                .add(params.curve.a).mod(p)
                .multiply(x).mod(p)
                .add(params.curve.b).mod(p)
            if (lhs != rhs) {
                throw ProtocolException("Peer P-256 point is not on secp256r1")
            }
            return ECPoint(x, y)
        }

        private fun bigIntToFixed32UnsignedBE(value: BigInteger): ByteArray {
            if (value.signum() < 0) {
                throw ProtocolException("Negative coordinate/secret cannot be 32-byte unsigned BE")
            }
            val raw = value.toByteArray()
            return when {
                raw.size == 32 -> raw
                raw.size == 33 && raw[0] == 0.toByte() -> raw.copyOfRange(1, 33)
                raw.size < 32 -> ByteArray(32).also { out ->
                    System.arraycopy(raw, 0, out, 32 - raw.size, raw.size)
                }
                else -> throw ProtocolException("Value exceeds 32 unsigned bytes (${raw.size})")
            }
        }
    }
}

object SessionCrypto {
    val PROTO_LABEL: ByteArray = "CONTROID-L7-V2-P256-AES256GCM".toByteArray(Charsets.US_ASCII)
    val CLIENT_AUTH_CONTEXT: ByteArray = "controid-v2-client-auth".toByteArray(Charsets.US_ASCII)
    val SERVER_AUTH_CONTEXT: ByteArray = "controid-v2-server-auth".toByteArray(Charsets.US_ASCII)

    private val INFO_C2S_KEY = "controid-v2-c2s-key".toByteArray(Charsets.US_ASCII)
    private val INFO_S2C_KEY = "controid-v2-s2c-key".toByteArray(Charsets.US_ASCII)
    private val INFO_C2S_IV = "controid-v2-c2s-iv".toByteArray(Charsets.US_ASCII)
    private val INFO_S2C_IV = "controid-v2-s2c-iv".toByteArray(Charsets.US_ASCII)
    private val INFO_SERVER_MAC = "controid-v2-server-mac".toByteArray(Charsets.US_ASCII)

    const val RECORD_HEADER_SIZE: Int = 3
    const val MIN_ENCRYPTED_CIPHERTEXT_LEN: Int =
        ProtocolConstants.HEADER_SIZE + ProtocolConstants.GCM_TAG_SIZE
    const val MAX_ENCRYPTED_CIPHERTEXT_LEN: Int =
        ProtocolConstants.MAX_FRAME_SIZE + ProtocolConstants.GCM_TAG_SIZE
    const val MAX_ENCRYPTED_RECORD_SIZE: Int =
        RECORD_HEADER_SIZE + MAX_ENCRYPTED_CIPHERTEXT_LEN

    fun computeClientTranscript(
        serverNonce: ByteArray,
        serverEphemeralPubkey: ByteArray,
        clientNonce: ByteArray,
        clientEphemeralPubkey: ByteArray
    ): ByteArray {
        require(serverNonce.size == 32) { "serverNonce must be 32 bytes" }
        require(serverEphemeralPubkey.size == 65) { "serverEphemeralPubkey must be 65 bytes" }
        require(clientNonce.size == 32) { "clientNonce must be 32 bytes" }
        require(clientEphemeralPubkey.size == 65) { "clientEphemeralPubkey must be 65 bytes" }

        return MessageDigest.getInstance("SHA-256").apply {
            update(PROTO_LABEL)
            update(serverNonce)
            update(serverEphemeralPubkey)
            update(clientNonce)
            update(clientEphemeralPubkey)
        }.digest()
    }

    fun computeFullTranscript(
        serverNonce: ByteArray,
        serverEphemeralPubkey: ByteArray,
        clientNonce: ByteArray,
        clientEphemeralPubkey: ByteArray,
        clientPubkey: ByteArray,
        serverPubkey: ByteArray
    ): ByteArray {
        require(serverNonce.size == 32) { "serverNonce must be 32 bytes" }
        require(serverEphemeralPubkey.size == 65) { "serverEphemeralPubkey must be 65 bytes" }
        require(clientNonce.size == 32) { "clientNonce must be 32 bytes" }
        require(clientEphemeralPubkey.size == 65) { "clientEphemeralPubkey must be 65 bytes" }
        require(clientPubkey.size == 32) { "clientPubkey must be 32 bytes" }
        require(serverPubkey.size == 32) { "serverPubkey must be 32 bytes" }

        return MessageDigest.getInstance("SHA-256").apply {
            update(PROTO_LABEL)
            update(serverNonce)
            update(serverEphemeralPubkey)
            update(clientNonce)
            update(clientEphemeralPubkey)
            update(clientPubkey)
            update(serverPubkey)
        }.digest()
    }

    fun buildClientAuthMessage(transcriptC: ByteArray): ByteArray {
        require(transcriptC.size == 32) { "transcriptC must be 32 bytes" }
        return ByteArray(CLIENT_AUTH_CONTEXT.size + 32).also { out ->
            System.arraycopy(CLIENT_AUTH_CONTEXT, 0, out, 0, CLIENT_AUTH_CONTEXT.size)
            System.arraycopy(transcriptC, 0, out, CLIENT_AUTH_CONTEXT.size, 32)
        }
    }

    fun buildServerAuthMessage(transcriptFull: ByteArray): ByteArray {
        require(transcriptFull.size == 32) { "transcriptFull must be 32 bytes" }
        return ByteArray(SERVER_AUTH_CONTEXT.size + 32).also { out ->
            System.arraycopy(SERVER_AUTH_CONTEXT, 0, out, 0, SERVER_AUTH_CONTEXT.size)
            System.arraycopy(transcriptFull, 0, out, SERVER_AUTH_CONTEXT.size, 32)
        }
    }

    fun hkdfSha256(
        salt: ByteArray,
        ikm: ByteArray,
        info: ByteArray,
        outputLength: Int
    ): ByteArray {
        val prk = hkdfExtract(salt, ikm)
        return try {
            hkdfExpand(prk, info, outputLength)
        } finally {
            prk.fill(0)
        }
    }

    fun deriveSessionKeys(sharedSecret: ByteArray, transcriptFull: ByteArray): SessionKeys {
        require(sharedSecret.size == 32) { "sharedSecret must be 32 bytes" }
        require(transcriptFull.size == 32) { "transcriptFull must be 32 bytes" }

        val prk = hkdfExtract(salt = transcriptFull, ikm = sharedSecret)
        return try {
            SessionKeys(
                c2sKey = hkdfExpand(prk, INFO_C2S_KEY, 32),
                s2cKey = hkdfExpand(prk, INFO_S2C_KEY, 32),
                c2sIv = hkdfExpand(prk, INFO_C2S_IV, 12),
                s2cIv = hkdfExpand(prk, INFO_S2C_IV, 12),
                serverVerifyMac = hkdfExpand(prk, INFO_SERVER_MAC, 32)
            )
        } finally {
            prk.fill(0)
        }
    }

    fun constantTimeEquals(a: ByteArray, b: ByteArray): Boolean = MessageDigest.isEqual(a, b)

    private fun hkdfExtract(salt: ByteArray, ikm: ByteArray): ByteArray {
        val effectiveSalt = if (salt.isEmpty()) ByteArray(SHA256_HASH_LEN) else salt
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(effectiveSalt, "HmacSHA256"))
        return mac.doFinal(ikm)
    }

    private fun hkdfExpand(prk: ByteArray, info: ByteArray, outputLength: Int): ByteArray {
        require(outputLength in 1..(255 * SHA256_HASH_LEN)) {
            "HKDF outputLength $outputLength out of range"
        }
        val mac = Mac.getInstance("HmacSHA256")
        val prkSpec = SecretKeySpec(prk, "HmacSHA256")
        val out = ByteArray(outputLength)
        var tPrev = ByteArray(0)
        var offset = 0
        var blockCounter = 1
        while (offset < outputLength) {
            mac.init(prkSpec)
            if (tPrev.isNotEmpty()) {
                mac.update(tPrev)
            }
            mac.update(info)
            mac.update(blockCounter.toByte())
            tPrev = mac.doFinal()
            val toCopy = minOf(tPrev.size, outputLength - offset)
            System.arraycopy(tPrev, 0, out, offset, toCopy)
            offset += toCopy
            blockCounter++
        }
        return out
    }

    private const val SHA256_HASH_LEN = 32
}

/**
 * Stateful AES-256-GCM record cipher with completely disjoint TX and RX instances, keys, IVs,
 * counters, and scratch arrays so concurrent reader and writer threads never contend.
 */
class SessionCipher private constructor(
    txKey: ByteArray,
    txBaseIv: ByteArray,
    rxKey: ByteArray,
    rxBaseIv: ByteArray
) {
    private val txLock = Any()
    private val txKeySpec = SecretKeySpec(txKey, "AES")
    private val txBaseIv = txBaseIv.copyOf()
    private val txCipher: Cipher = Cipher.getInstance("AES/GCM/NoPadding")
    private val txNonce = ByteArray(12)
    private val txAad = ByteArray(AAD_SIZE)
    private var txCounter: Long = 0L

    private val rxLock = Any()
    private val rxKeySpec = SecretKeySpec(rxKey, "AES")
    private val rxBaseIv = rxBaseIv.copyOf()
    private val rxCipher: Cipher = Cipher.getInstance("AES/GCM/NoPadding")
    private val rxNonce = ByteArray(12)
    private val rxAad = ByteArray(AAD_SIZE)
    private var rxCounter: Long = 0L

    /**
     * Encrypts a single v1 inner frame into `outRecord` as
     * `[0xAB, ct_len_hi, ct_len_lo, ciphertext_and_16byte_tag]`, returning total wire record bytes.
     */
    fun encryptRecord(
        plaintext: ByteArray,
        plaintextOffset: Int,
        plaintextLen: Int,
        outRecord: ByteArray,
        outOffset: Int = 0
    ): Int {
        if (plaintextLen < ProtocolConstants.HEADER_SIZE ||
            plaintextLen > ProtocolConstants.MAX_FRAME_SIZE ||
            plaintextOffset < 0 ||
            plaintextOffset + plaintextLen > plaintext.size
        ) {
            throw ProtocolException("Invalid plaintext frame bounds for encryption: $plaintextLen")
        }
        val ctLen = plaintextLen + ProtocolConstants.GCM_TAG_SIZE
        val totalLen = SessionCrypto.RECORD_HEADER_SIZE + ctLen
        if (outOffset < 0 || outOffset + totalLen > outRecord.size) {
            throw ProtocolException("Encrypted output buffer too small for $totalLen bytes")
        }

        synchronized(txLock) {
            if (txCounter == COUNTER_LIMIT_SENTINEL) {
                throw ProtocolException("TX AES-GCM nonce counter overflow")
            }
            val seq = txCounter
            buildNonce(txBaseIv, seq, txNonce)
            buildAad(ctLen, seq, txAad)

            outRecord[outOffset] = ProtocolConstants.ENCRYPTED_MAGIC_BYTE
            outRecord[outOffset + 1] = ((ctLen ushr 8) and 0xFF).toByte()
            outRecord[outOffset + 2] = (ctLen and 0xFF).toByte()

            val written = try {
                txCipher.init(
                    Cipher.ENCRYPT_MODE,
                    txKeySpec,
                    GCMParameterSpec(GCM_TAG_BITS, txNonce)
                )
                txCipher.updateAAD(txAad)
                txCipher.doFinal(
                    plaintext,
                    plaintextOffset,
                    plaintextLen,
                    outRecord,
                    outOffset + SessionCrypto.RECORD_HEADER_SIZE
                )
            } catch (e: GeneralSecurityException) {
                throw ProtocolException("AES-256-GCM encryption failed", e)
            }
            if (written != ctLen) {
                throw ProtocolException("Unexpected encrypted length $written (expected $ctLen)")
            }
            txCounter = seq + 1L
            return totalLen
        }
    }

    /**
     * Decrypts `[ciphertext_and_16byte_tag]` of length [ctLen] into [outPlaintext], returning
     * the plaintext length. Caller should provide at least [ctLen] bytes in [outPlaintext] from
     * [outOffset] to satisfy any JCA provider's `getOutputSize(ctLen)` check.
     */
    fun decryptRecord(
        ciphertextAndTag: ByteArray,
        ctOffset: Int,
        ctLen: Int,
        outPlaintext: ByteArray,
        outOffset: Int = 0
    ): Int {
        if (ctLen < SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN ||
            ctLen > SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN
        ) {
            throw ProtocolException(
                "Encrypted record length $ctLen out of bounds " +
                    "(${SessionCrypto.MIN_ENCRYPTED_CIPHERTEXT_LEN}..${SessionCrypto.MAX_ENCRYPTED_CIPHERTEXT_LEN})"
            )
        }
        if (ctOffset < 0 || ctOffset + ctLen > ciphertextAndTag.size) {
            throw ProtocolException("Truncated encrypted record buffer")
        }
        if (outOffset < 0 || outOffset + ctLen > outPlaintext.size) {
            throw ProtocolException("Decryption output buffer too small")
        }

        synchronized(rxLock) {
            if (rxCounter == COUNTER_LIMIT_SENTINEL) {
                throw ProtocolException("RX AES-GCM nonce counter overflow")
            }
            val seq = rxCounter
            buildNonce(rxBaseIv, seq, rxNonce)
            buildAad(ctLen, seq, rxAad)

            val ptLen = try {
                rxCipher.init(
                    Cipher.DECRYPT_MODE,
                    rxKeySpec,
                    GCMParameterSpec(GCM_TAG_BITS, rxNonce)
                )
                rxCipher.updateAAD(rxAad)
                rxCipher.doFinal(ciphertextAndTag, ctOffset, ctLen, outPlaintext, outOffset)
            } catch (e: GeneralSecurityException) {
                throw ProtocolException("AES-256-GCM decryption/authentication failed", e)
            }
            val expectedPtLen = ctLen - ProtocolConstants.GCM_TAG_SIZE
            if (ptLen != expectedPtLen) {
                throw ProtocolException("Unexpected decrypted length $ptLen (expected $expectedPtLen)")
            }
            rxCounter = seq + 1L
            return ptLen
        }
    }

    companion object {
        private const val GCM_TAG_BITS = ProtocolConstants.GCM_TAG_SIZE * 8
        private const val AAD_SIZE = 11
        private const val COUNTER_LIMIT_SENTINEL = -1L // 0xFFFF_FFFF_FFFF_FFFFu

        fun forServer(keys: SessionKeys): SessionCipher = SessionCipher(
            txKey = keys.s2cKey,
            txBaseIv = keys.s2cIv,
            rxKey = keys.c2sKey,
            rxBaseIv = keys.c2sIv
        )

        fun forClient(keys: SessionKeys): SessionCipher = SessionCipher(
            txKey = keys.c2sKey,
            txBaseIv = keys.c2sIv,
            rxKey = keys.s2cKey,
            rxBaseIv = keys.s2cIv
        )

        private fun buildNonce(baseIv: ByteArray, counter: Long, outNonce: ByteArray) {
            outNonce[0] = baseIv[0]
            outNonce[1] = baseIv[1]
            outNonce[2] = baseIv[2]
            outNonce[3] = baseIv[3]
            for (i in 0 until 8) {
                val shift = (7 - i) * 8
                val ctrByte = ((counter ushr shift) and 0xFFL).toInt()
                outNonce[4 + i] = (baseIv[4 + i].toInt() xor ctrByte).toByte()
            }
        }

        private fun buildAad(ctLen: Int, counter: Long, outAad: ByteArray) {
            outAad[0] = ProtocolConstants.ENCRYPTED_MAGIC_BYTE
            outAad[1] = ((ctLen ushr 8) and 0xFF).toByte()
            outAad[2] = (ctLen and 0xFF).toByte()
            for (i in 0 until 8) {
                val shift = (7 - i) * 8
                outAad[3 + i] = ((counter ushr shift) and 0xFFL).toByte()
            }
        }
    }
}

use ring::rand::{SecureRandom, SystemRandom};
use ring::{aead, agreement, digest, hkdf};
use std::fmt;
use std::hint::black_box;
use thiserror::Error;

pub const PROTO_LABEL: &[u8] = b"CONTROID-L7-V2-P256-AES256GCM";
pub const CLIENT_AUTH_CONTEXT: &[u8] = b"controid-v2-client-auth";
pub const SERVER_AUTH_CONTEXT: &[u8] = b"controid-v2-server-auth";

pub const ENCRYPTED_MAGIC_BYTE: u8 = 0xAB;
pub const GCM_TAG_LEN: usize = 16;
pub const GCM_NONCE_LEN: usize = 12;
pub const AES_256_KEY_LEN: usize = 32;
pub const P256_PUBLIC_KEY_LEN: usize = 65;
pub const AAD_LEN: usize = 11;

const HKDF_INFO_C2S_KEY: &[u8] = b"controid-v2-c2s-key";
const HKDF_INFO_S2C_KEY: &[u8] = b"controid-v2-s2c-key";
const HKDF_INFO_C2S_IV: &[u8] = b"controid-v2-c2s-iv";
const HKDF_INFO_S2C_IV: &[u8] = b"controid-v2-s2c-iv";
const HKDF_INFO_SERVER_MAC: &[u8] = b"controid-v2-server-mac";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CryptoError {
    #[error("ephemeral key generation failed")]
    KeyGenFailed,
    #[error("invalid peer ephemeral public key")]
    InvalidPeerPublicKey,
    #[error("ecdh key agreement failed")]
    KeyAgreementFailed,
    #[error("hkdf key derivation failed")]
    KdfFailed,
    #[error("server verification mac mismatch")]
    MacVerificationFailed,
    #[error("aead encryption failed")]
    EncryptFailed,
    #[error("aead decryption failed")]
    DecryptFailed,
    #[error("record sequence number exhausted")]
    SequenceOverflow,
    #[error("encrypted record exceeds maximum length")]
    RecordTooLarge,
    #[error("invalid encrypted record header")]
    InvalidRecordHeader,
}

struct HkdfOutputLen(usize);

impl hkdf::KeyType for HkdfOutputLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// Validates that `peer_pub` is a 65-byte uncompressed SEC1 P-256 public point (`0x04 || X || Y`).
pub fn validate_p256_public_key(peer_pub: &[u8]) -> Result<&[u8; P256_PUBLIC_KEY_LEN], CryptoError> {
    let arr: &[u8; P256_PUBLIC_KEY_LEN] = peer_pub
        .try_into()
        .map_err(|_| CryptoError::InvalidPeerPublicKey)?;
    if arr[0] != 0x04 {
        return Err(CryptoError::InvalidPeerPublicKey);
    }
    Ok(arr)
}

/// Ephemeral NIST P-256 ECDH key pair used for single-session forward secrecy.
pub struct EphemeralKeyPair {
    private_key: agreement::EphemeralPrivateKey,
    public_key: [u8; P256_PUBLIC_KEY_LEN],
}

impl fmt::Debug for EphemeralKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralKeyPair")
            .field("public_key", &self.public_key.as_slice())
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl EphemeralKeyPair {
    /// Generates a fresh P-256 ephemeral key pair from the OS CSPRNG.
    pub fn generate() -> Result<Self, CryptoError> {
        let rng = SystemRandom::new();
        let private_key = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
            .map_err(|_| CryptoError::KeyGenFailed)?;
        let pub_key = private_key
            .compute_public_key()
            .map_err(|_| CryptoError::KeyGenFailed)?;
        let validated = validate_p256_public_key(pub_key.as_ref())?;
        Ok(Self {
            private_key,
            public_key: *validated,
        })
    }

    /// Returns the uncompressed SEC1 P-256 public key (`0x04 || X(32 BE) || Y(32 BE)`).
    pub fn public_key_bytes(&self) -> [u8; P256_PUBLIC_KEY_LEN] {
        self.public_key
    }

    /// Performs ECDH P-256 agreement with `peer_pub` and returns the 32-byte raw shared secret.
    pub fn agree(self, peer_pub: &[u8]) -> Result<[u8; 32], CryptoError> {
        let validated = validate_p256_public_key(peer_pub)?;
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, validated.as_slice());
        agreement::agree_ephemeral(self.private_key, &peer, |secret| {
            <[u8; 32]>::try_from(secret).map_err(|_| CryptoError::KeyAgreementFailed)
        })
        .map_err(|_| CryptoError::KeyAgreementFailed)?
    }
}

fn transcript_prefix_ctx(
    server_nonce: &[u8; 32],
    server_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
    client_nonce: &[u8; 32],
    client_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
) -> digest::Context {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(PROTO_LABEL);
    ctx.update(server_nonce);
    ctx.update(server_ephemeral_pubkey);
    ctx.update(client_nonce);
    ctx.update(client_ephemeral_pubkey);
    ctx
}

fn finish_sha256(ctx: digest::Context) -> [u8; 32] {
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn build_auth_sign_payload(context: &[u8], transcript: &[u8; 32]) -> [u8; 55] {
    debug_assert_eq!(context.len(), 23);
    let mut out = [0u8; 55];
    out[..23].copy_from_slice(context);
    out[23..].copy_from_slice(transcript);
    out
}

/// Computes `SHA-256(PROTO_LABEL || server_nonce || server_ephemeral_pubkey || client_nonce || client_ephemeral_pubkey)`.
pub fn compute_transcript_c(
    server_nonce: &[u8; 32],
    server_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
    client_nonce: &[u8; 32],
    client_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
) -> [u8; 32] {
    let ctx = transcript_prefix_ctx(
        server_nonce,
        server_ephemeral_pubkey,
        client_nonce,
        client_ephemeral_pubkey,
    );
    finish_sha256(ctx)
}

/// Builds the 55-byte Ed25519 signature input `CLIENT_AUTH_CONTEXT || transcript_c`.
pub fn client_auth_sign_payload(transcript_c: &[u8; 32]) -> [u8; 55] {
    build_auth_sign_payload(CLIENT_AUTH_CONTEXT, transcript_c)
}

/// Computes `SHA-256(PROTO_LABEL || server_nonce || server_ephemeral_pubkey || client_nonce || client_ephemeral_pubkey || client_pubkey || server_pubkey)`.
pub fn compute_transcript_full(
    server_nonce: &[u8; 32],
    server_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
    client_nonce: &[u8; 32],
    client_ephemeral_pubkey: &[u8; P256_PUBLIC_KEY_LEN],
    client_pubkey: &[u8; 32],
    server_pubkey: &[u8; 32],
) -> [u8; 32] {
    let mut ctx = transcript_prefix_ctx(
        server_nonce,
        server_ephemeral_pubkey,
        client_nonce,
        client_ephemeral_pubkey,
    );
    ctx.update(client_pubkey);
    ctx.update(server_pubkey);
    finish_sha256(ctx)
}

/// Builds the 55-byte Ed25519 signature input `SERVER_AUTH_CONTEXT || transcript_full`.
pub fn server_auth_sign_payload(transcript_full: &[u8; 32]) -> [u8; 55] {
    build_auth_sign_payload(SERVER_AUTH_CONTEXT, transcript_full)
}

/// Verifies `server_verify_mac` in constant time.
pub fn verify_server_mac(expected: &[u8; 32], actual: &[u8; 32]) -> Result<(), CryptoError> {
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(actual.iter()) {
        diff |= black_box(*a ^ *b);
    }
    if black_box(diff) == 0 {
        Ok(())
    } else {
        Err(CryptoError::MacVerificationFailed)
    }
}

fn expand_fixed<const N: usize>(prk: &hkdf::Prk, info: &[u8]) -> Result<[u8; N], CryptoError> {
    let mut out = [0u8; N];
    let info_slices = [info];
    let okm = prk
        .expand(&info_slices, HkdfOutputLen(N))
        .map_err(|_| CryptoError::KdfFailed)?;
    okm.fill(&mut out).map_err(|_| CryptoError::KdfFailed)?;
    Ok(out)
}

/// Directional AES-256-GCM keys, base IVs, and server confirmation MAC derived from HKDF-SHA256.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionKeys {
    pub c2s_key: [u8; AES_256_KEY_LEN],
    pub s2c_key: [u8; AES_256_KEY_LEN],
    pub c2s_iv: [u8; GCM_NONCE_LEN],
    pub s2c_iv: [u8; GCM_NONCE_LEN],
    pub server_verify_mac: [u8; 32],
}

impl fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionKeys")
            .field("c2s_key", &"<redacted>")
            .field("s2c_key", &"<redacted>")
            .field("c2s_iv", &"<redacted>")
            .field("s2c_iv", &"<redacted>")
            .field("server_verify_mac", &"<redacted>")
            .finish()
    }
}

impl SessionKeys {
    /// Derives session keys and confirmation MAC via HKDF-SHA256(`salt = transcript_full`, `ikm = shared_secret`).
    pub fn derive(shared_secret: &[u8; 32], transcript_full: &[u8; 32]) -> Result<Self, CryptoError> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, transcript_full);
        let prk = salt.extract(shared_secret);
        Ok(Self {
            c2s_key: expand_fixed::<AES_256_KEY_LEN>(&prk, HKDF_INFO_C2S_KEY)?,
            s2c_key: expand_fixed::<AES_256_KEY_LEN>(&prk, HKDF_INFO_S2C_KEY)?,
            c2s_iv: expand_fixed::<GCM_NONCE_LEN>(&prk, HKDF_INFO_C2S_IV)?,
            s2c_iv: expand_fixed::<GCM_NONCE_LEN>(&prk, HKDF_INFO_S2C_IV)?,
            server_verify_mac: expand_fixed::<32>(&prk, HKDF_INFO_SERVER_MAC)?,
        })
    }

    /// Constant-time comparison against a peer-supplied `server_verify_mac`.
    pub fn verify_server_mac(&self, actual: &[u8; 32]) -> Result<(), CryptoError> {
        verify_server_mac(&self.server_verify_mac, actual)
    }
}

/// Stateful directional AES-256-GCM cipher for v2 encrypted wire records (`0xAB`).
pub struct SessionCipher {
    tx_key: aead::LessSafeKey,
    rx_key: aead::LessSafeKey,
    tx_iv: [u8; GCM_NONCE_LEN],
    rx_iv: [u8; GCM_NONCE_LEN],
    tx_counter: u64,
    rx_counter: u64,
}

impl fmt::Debug for SessionCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCipher")
            .field("tx_counter", &self.tx_counter)
            .field("rx_counter", &self.rx_counter)
            .field("tx_key", &"<redacted>")
            .field("rx_key", &"<redacted>")
            .field("tx_iv", &"<redacted>")
            .field("rx_iv", &"<redacted>")
            .finish()
    }
}

impl SessionCipher {
    fn new(
        tx_key_bytes: &[u8; AES_256_KEY_LEN],
        tx_iv: [u8; GCM_NONCE_LEN],
        rx_key_bytes: &[u8; AES_256_KEY_LEN],
        rx_iv: [u8; GCM_NONCE_LEN],
    ) -> Self {
        let tx_unbound = aead::UnboundKey::new(&aead::AES_256_GCM, tx_key_bytes)
            .expect("AES-256-GCM requires a 32-byte key");
        let rx_unbound = aead::UnboundKey::new(&aead::AES_256_GCM, rx_key_bytes)
            .expect("AES-256-GCM requires a 32-byte key");
        Self {
            tx_key: aead::LessSafeKey::new(tx_unbound),
            rx_key: aead::LessSafeKey::new(rx_unbound),
            tx_iv,
            rx_iv,
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    /// Creates a client-side cipher (`tx = c2s`, `rx = s2c`).
    pub fn from_client_keys(keys: &SessionKeys) -> Self {
        Self::new(&keys.c2s_key, keys.c2s_iv, &keys.s2c_key, keys.s2c_iv)
    }

    /// Creates a server-side cipher (`tx = s2c`, `rx = c2s`).
    pub fn from_server_keys(keys: &SessionKeys) -> Self {
        Self::new(&keys.s2c_key, keys.s2c_iv, &keys.c2s_key, keys.c2s_iv)
    }

    pub fn tx_counter(&self) -> u64 {
        self.tx_counter
    }

    pub fn rx_counter(&self) -> u64 {
        self.rx_counter
    }

    fn build_nonce(base_iv: &[u8; GCM_NONCE_LEN], counter: u64) -> aead::Nonce {
        let mut nonce = *base_iv;
        let ctr_be = counter.to_be_bytes();
        for (dst, src) in nonce[4..].iter_mut().zip(ctr_be.iter()) {
            *dst ^= *src;
        }
        aead::Nonce::assume_unique_for_key(nonce)
    }

    fn build_aad(ct_len: u16, counter: u64) -> [u8; AAD_LEN] {
        let mut aad = [0u8; AAD_LEN];
        aad[0] = ENCRYPTED_MAGIC_BYTE;
        aad[1..3].copy_from_slice(&ct_len.to_be_bytes());
        aad[3..11].copy_from_slice(&counter.to_be_bytes());
        aad
    }

    /// Encrypts `plaintext_in_out` in place using the current `tx_counter` and returns the 16-byte GCM tag.
    pub fn seal_in_place_separate_tag(
        &mut self,
        plaintext_in_out: &mut [u8],
    ) -> Result<[u8; GCM_TAG_LEN], CryptoError> {
        if self.tx_counter == u64::MAX {
            return Err(CryptoError::SequenceOverflow);
        }
        let ct_len = plaintext_in_out
            .len()
            .checked_add(GCM_TAG_LEN)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or(CryptoError::RecordTooLarge)?;

        let nonce = Self::build_nonce(&self.tx_iv, self.tx_counter);
        let aad = Self::build_aad(ct_len, self.tx_counter);
        let tag = self
            .tx_key
            .seal_in_place_separate_tag(nonce, aead::Aad::from(&aad), plaintext_in_out)
            .map_err(|_| CryptoError::EncryptFailed)?;

        self.tx_counter += 1;
        let mut out_tag = [0u8; GCM_TAG_LEN];
        out_tag.copy_from_slice(tag.as_ref());
        Ok(out_tag)
    }

    /// Decrypts and authenticates `ct_and_tag` in place using the current `rx_counter`, returning the plaintext slice.
    pub fn decrypt_in_place<'a>(
        &mut self,
        ct_and_tag: &'a mut [u8],
    ) -> Result<&'a [u8], CryptoError> {
        if self.rx_counter == u64::MAX {
            return Err(CryptoError::SequenceOverflow);
        }
        if ct_and_tag.len() < GCM_TAG_LEN {
            return Err(CryptoError::DecryptFailed);
        }
        let ct_len = u16::try_from(ct_and_tag.len()).map_err(|_| CryptoError::RecordTooLarge)?;

        let nonce = Self::build_nonce(&self.rx_iv, self.rx_counter);
        let aad = Self::build_aad(ct_len, self.rx_counter);
        let pt_len = self
            .rx_key
            .open_in_place(nonce, aead::Aad::from(&aad), ct_and_tag)
            .map_err(|_| CryptoError::DecryptFailed)?
            .len();

        self.rx_counter += 1;
        Ok(&ct_and_tag[..pt_len])
    }

    /// Encrypts `plaintext` into a full `[0xAB, ct_len_hi, ct_len_lo, ciphertext_and_tag...]` wire record.
    pub fn encrypt_record(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if self.tx_counter == u64::MAX {
            return Err(CryptoError::SequenceOverflow);
        }
        let ct_len = plaintext
            .len()
            .checked_add(GCM_TAG_LEN)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or(CryptoError::RecordTooLarge)?;

        let mut out = Vec::with_capacity(3 + ct_len as usize);
        out.push(ENCRYPTED_MAGIC_BYTE);
        out.extend_from_slice(&ct_len.to_be_bytes());
        out.extend_from_slice(plaintext);
        let tag = self.seal_in_place_separate_tag(&mut out[3..])?;
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Validates and decrypts a full `[0xAB, ct_len_hi, ct_len_lo, ciphertext_and_tag...]` wire record.
    pub fn decrypt_record(&mut self, record: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if record.len() < 3 + GCM_TAG_LEN || record[0] != ENCRYPTED_MAGIC_BYTE {
            return Err(CryptoError::InvalidRecordHeader);
        }
        let declared_ct_len = u16::from_be_bytes([record[1], record[2]]) as usize;
        if record.len() != 3 + declared_ct_len {
            return Err(CryptoError::InvalidRecordHeader);
        }
        let mut buf = record[3..].to_vec();
        let pt = self.decrypt_in_place(&mut buf)?;
        Ok(pt.to_vec())
    }
}

pub fn random_bytes_32() -> Result<[u8; 32], CryptoError> {
    let mut out = [0u8; 32];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| CryptoError::KeyGenFailed)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::IdentityKeyPair;
    use ring::hmac;

    fn rfc5869_hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Vec<u8> {
        let salt_key = hmac::Key::new(hmac::HMAC_SHA256, salt);
        let prk = hmac::sign(&salt_key, ikm);
        let prk_key = hmac::Key::new(hmac::HMAC_SHA256, prk.as_ref());

        let mut out = Vec::with_capacity(len);
        let mut prev: Vec<u8> = Vec::new();
        let mut counter = 1u8;
        while out.len() < len {
            let mut ctx = hmac::Context::with_key(&prk_key);
            ctx.update(&prev);
            ctx.update(info);
            ctx.update(&[counter]);
            let block = ctx.sign();
            prev = block.as_ref().to_vec();
            let take = (len - out.len()).min(prev.len());
            out.extend_from_slice(&prev[..take]);
            counter += 1;
        }
        out
    }

    #[test]
    fn ecdh_p256_symmetry_and_invalid_peer_key_rejection() {
        let client = EphemeralKeyPair::generate().unwrap();
        let server = EphemeralKeyPair::generate().unwrap();
        let client_pub = client.public_key_bytes();
        let server_pub = server.public_key_bytes();

        assert_eq!(client_pub.len(), 65);
        assert_eq!(client_pub[0], 0x04);
        assert_eq!(server_pub.len(), 65);
        assert_eq!(server_pub[0], 0x04);

        let shared_c = client.agree(&server_pub).unwrap();
        let shared_s = server.agree(&client_pub).unwrap();
        assert_eq!(shared_c, shared_s);

        // Wrong lengths and compressed prefix rejected before agreement
        assert_eq!(
            EphemeralKeyPair::generate().unwrap().agree(&[0x04; 64]),
            Err(CryptoError::InvalidPeerPublicKey)
        );
        assert_eq!(
            EphemeralKeyPair::generate().unwrap().agree(&[0x04; 66]),
            Err(CryptoError::InvalidPeerPublicKey)
        );
        let mut bad_prefix = server_pub;
        bad_prefix[0] = 0x02;
        assert_eq!(
            EphemeralKeyPair::generate().unwrap().agree(&bad_prefix),
            Err(CryptoError::InvalidPeerPublicKey)
        );

        // Off-curve / point-at-infinity coordinates rejected by ring ECDH
        let mut zero_point = [0u8; 65];
        zero_point[0] = 0x04;
        assert_eq!(
            EphemeralKeyPair::generate().unwrap().agree(&zero_point),
            Err(CryptoError::KeyAgreementFailed)
        );
    }

    #[test]
    fn deterministic_transcript_hkdf_and_aes_gcm_vectors() {
        let server_nonce = [0x11u8; 32];
        let mut server_eph = [0x22u8; 65];
        server_eph[0] = 0x04;
        let client_nonce = [0x33u8; 32];
        let mut client_eph = [0x44u8; 65];
        client_eph[0] = 0x04;
        let client_id = [0x55u8; 32];
        let server_id = [0x66u8; 32];
        let shared_secret = [0x77u8; 32];

        let tc = compute_transcript_c(&server_nonce, &server_eph, &client_nonce, &client_eph);
        let client_sig_payload = client_auth_sign_payload(&tc);
        assert_eq!(&client_sig_payload[..23], CLIENT_AUTH_CONTEXT);
        assert_eq!(&client_sig_payload[23..], &tc);

        let tf = compute_transcript_full(
            &server_nonce,
            &server_eph,
            &client_nonce,
            &client_eph,
            &client_id,
            &server_id,
        );
        let server_sig_payload = server_auth_sign_payload(&tf);
        assert_eq!(&server_sig_payload[..23], SERVER_AUTH_CONTEXT);
        assert_eq!(&server_sig_payload[23..], &tf);
        assert_ne!(tc, tf);

        let keys = SessionKeys::derive(&shared_secret, &tf).unwrap();
        assert_eq!(
            keys.c2s_key.as_slice(),
            rfc5869_hkdf_sha256(&tf, &shared_secret, b"controid-v2-c2s-key", 32).as_slice()
        );
        assert_eq!(
            keys.s2c_key.as_slice(),
            rfc5869_hkdf_sha256(&tf, &shared_secret, b"controid-v2-s2c-key", 32).as_slice()
        );
        assert_eq!(
            keys.c2s_iv.as_slice(),
            rfc5869_hkdf_sha256(&tf, &shared_secret, b"controid-v2-c2s-iv", 12).as_slice()
        );
        assert_eq!(
            keys.s2c_iv.as_slice(),
            rfc5869_hkdf_sha256(&tf, &shared_secret, b"controid-v2-s2c-iv", 12).as_slice()
        );
        assert_eq!(
            keys.server_verify_mac.as_slice(),
            rfc5869_hkdf_sha256(&tf, &shared_secret, b"controid-v2-server-mac", 32).as_slice()
        );

        keys.verify_server_mac(&keys.server_verify_mac).unwrap();
        let mut bad_mac = keys.server_verify_mac;
        bad_mac[0] ^= 0x01;
        assert_eq!(
            keys.verify_server_mac(&bad_mac),
            Err(CryptoError::MacVerificationFailed)
        );

        // Deterministic AES-256-GCM vector check against independent ring::aead seal
        let mut client = SessionCipher::from_client_keys(&keys);
        let mut server = SessionCipher::from_server_keys(&keys);
        let pt = b"controid-deterministic-plaintext";
        let record = client.encrypt_record(pt).unwrap();

        let expected_ct_len = (pt.len() + 16) as u16;
        assert_eq!(record[0], ENCRYPTED_MAGIC_BYTE);
        assert_eq!(&record[1..3], &expected_ct_len.to_be_bytes());

        let mut expected_aad = [0u8; 11];
        expected_aad[0] = ENCRYPTED_MAGIC_BYTE;
        expected_aad[1..3].copy_from_slice(&expected_ct_len.to_be_bytes());
        expected_aad[3..11].copy_from_slice(&0u64.to_be_bytes());
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &keys.c2s_key).unwrap();
        let ref_key = aead::LessSafeKey::new(unbound);
        let mut ref_buf = pt.to_vec();
        ref_key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(keys.c2s_iv),
                aead::Aad::from(&expected_aad),
                &mut ref_buf,
            )
            .unwrap();
        assert_eq!(&record[3..], ref_buf.as_slice());

        let opened = server.decrypt_record(&record).unwrap();
        assert_eq!(opened, pt);
    }

    #[test]
    fn full_mutual_auth_and_bidirectional_roundtrip() {
        let (client_id, _) = IdentityKeyPair::generate().unwrap();
        let (server_id, _) = IdentityKeyPair::generate().unwrap();
        let server_nonce = random_bytes_32().unwrap();
        let client_nonce = random_bytes_32().unwrap();
        let server_eph = EphemeralKeyPair::generate().unwrap();
        let client_eph = EphemeralKeyPair::generate().unwrap();
        let server_eph_pub = server_eph.public_key_bytes();
        let client_eph_pub = client_eph.public_key_bytes();

        let tc = compute_transcript_c(&server_nonce, &server_eph_pub, &client_nonce, &client_eph_pub);
        let client_sig = client_id.sign(&client_auth_sign_payload(&tc));

        // Server verifies client signature
        IdentityKeyPair::verify_ed25519(
            &client_id.public_key_bytes(),
            &client_auth_sign_payload(&tc),
            &client_sig,
        )
        .unwrap();

        let tf_s = compute_transcript_full(
            &server_nonce,
            &server_eph_pub,
            &client_nonce,
            &client_eph_pub,
            &client_id.public_key_bytes(),
            &server_id.public_key_bytes(),
        );
        let server_sig = server_id.sign(&server_auth_sign_payload(&tf_s));
        let server_shared = server_eph.agree(&client_eph_pub).unwrap();
        let server_keys = SessionKeys::derive(&server_shared, &tf_s).unwrap();

        // Client verifies server signature & server_verify_mac
        let tf_c = compute_transcript_full(
            &server_nonce,
            &server_eph_pub,
            &client_nonce,
            &client_eph_pub,
            &client_id.public_key_bytes(),
            &server_id.public_key_bytes(),
        );
        IdentityKeyPair::verify_ed25519(
            &server_id.public_key_bytes(),
            &server_auth_sign_payload(&tf_c),
            &server_sig,
        )
        .unwrap();
        let client_shared = client_eph.agree(&server_eph_pub).unwrap();
        let client_keys = SessionKeys::derive(&client_shared, &tf_c).unwrap();
        client_keys
            .verify_server_mac(&server_keys.server_verify_mac)
            .unwrap();

        let mut c_cipher = SessionCipher::from_client_keys(&client_keys);
        let mut s_cipher = SessionCipher::from_server_keys(&server_keys);

        for i in 0..5u8 {
            let msg_c2s = vec![i; (i as usize + 1) * 17];
            let rec_c2s = c_cipher.encrypt_record(&msg_c2s).unwrap();
            assert_eq!(s_cipher.decrypt_record(&rec_c2s).unwrap(), msg_c2s);

            let msg_s2c = vec![0xA0 + i; (i as usize + 1) * 13];
            let rec_s2c = s_cipher.encrypt_record(&msg_s2c).unwrap();
            assert_eq!(c_cipher.decrypt_record(&rec_s2c).unwrap(), msg_s2c);
        }
        assert_eq!(c_cipher.tx_counter(), 5);
        assert_eq!(s_cipher.rx_counter(), 5);
        assert_eq!(s_cipher.tx_counter(), 5);
        assert_eq!(c_cipher.rx_counter(), 5);
    }

    #[test]
    fn reject_tampered_ciphertext_header_and_aad() {
        let keys = SessionKeys::derive(&[0x42; 32], &[0x24; 32]).unwrap();
        let mut client = SessionCipher::from_client_keys(&keys);
        let mut server = SessionCipher::from_server_keys(&keys);

        let record = client.encrypt_record(b"secret payload").unwrap();

        // Tamper ciphertext byte
        let mut bad_ct = record.clone();
        bad_ct[5] ^= 0x01;
        assert_eq!(server.decrypt_record(&bad_ct), Err(CryptoError::DecryptFailed));

        // Tamper GCM tag byte
        let mut bad_tag = record.clone();
        let last = bad_tag.len() - 1;
        bad_tag[last] ^= 0x80;
        assert_eq!(server.decrypt_record(&bad_tag), Err(CryptoError::DecryptFailed));

        // Tamper record header magic
        let mut bad_magic = record.clone();
        bad_magic[0] = 0xAA;
        assert_eq!(
            server.decrypt_record(&bad_magic),
            Err(CryptoError::InvalidRecordHeader)
        );

        // Tamper length in header (fails header length check)
        let mut bad_len = record.clone();
        bad_len[2] ^= 0x01;
        assert_eq!(
            server.decrypt_record(&bad_len),
            Err(CryptoError::InvalidRecordHeader)
        );

        // Tamper AAD ct_len directly in decrypt_in_place by duplicating/extending ct_and_tag
        let mut extended = record[3..].to_vec();
        extended.push(0x00);
        assert_eq!(
            server.decrypt_in_place(&mut extended),
            Err(CryptoError::DecryptFailed)
        );

        // Original uncorrupted record still succeeds because rx_counter wasn't bumped on failures
        assert_eq!(server.decrypt_record(&record).unwrap(), b"secret payload");
    }

    #[test]
    fn reject_replay_and_out_of_order_records() {
        let keys = SessionKeys::derive(&[0xAA; 32], &[0xBB; 32]).unwrap();
        let mut client = SessionCipher::from_client_keys(&keys);
        let mut server = SessionCipher::from_server_keys(&keys);

        let r0 = client.encrypt_record(b"msg0").unwrap();
        let r1 = client.encrypt_record(b"msg1").unwrap();

        // Out-of-order: r1 cannot be decrypted at counter 0
        assert_eq!(server.decrypt_record(&r1), Err(CryptoError::DecryptFailed));

        // Legitimate order succeeds
        assert_eq!(server.decrypt_record(&r0).unwrap(), b"msg0");
        assert_eq!(server.decrypt_record(&r1).unwrap(), b"msg1");

        // Replay of r0 or r1 rejected at counter 2
        assert_eq!(server.decrypt_record(&r0), Err(CryptoError::DecryptFailed));
        assert_eq!(server.decrypt_record(&r1), Err(CryptoError::DecryptFailed));
    }

    #[test]
    fn sequence_overflow_guard_blocks_u64_max() {
        let keys = SessionKeys::derive(&[0x12; 32], &[0x34; 32]).unwrap();
        let mut client = SessionCipher::from_client_keys(&keys);
        let mut server = SessionCipher::from_server_keys(&keys);

        client.tx_counter = u64::MAX - 1;
        server.rx_counter = u64::MAX - 1;

        let rec = client.encrypt_record(b"last-valid").unwrap();
        assert_eq!(client.tx_counter(), u64::MAX);
        assert_eq!(
            client.encrypt_record(b"overflow"),
            Err(CryptoError::SequenceOverflow)
        );

        assert_eq!(server.decrypt_record(&rec).unwrap(), b"last-valid");
        assert_eq!(server.rx_counter(), u64::MAX);
        assert_eq!(
            server.decrypt_record(&rec),
            Err(CryptoError::SequenceOverflow)
        );
    }

    #[test]
    fn debug_impls_redact_secret_material() {
        let eph = EphemeralKeyPair::generate().unwrap();
        let eph_dbg = format!("{eph:?}");
        assert!(eph_dbg.contains("<redacted>"));

        let keys = SessionKeys::derive(&[0xDE; 32], &[0xAD; 32]).unwrap();
        let keys_dbg = format!("{keys:?}");
        assert!(keys_dbg.contains("<redacted>"));
        assert!(!keys_dbg.contains('['));

        let cipher = SessionCipher::from_client_keys(&keys);
        let cipher_dbg = format!("{cipher:?}");
        assert!(cipher_dbg.contains("<redacted>"));
        assert!(cipher_dbg.contains("tx_counter: 0"));
        assert!(!cipher_dbg.contains('['));
    }
}

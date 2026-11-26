use crate::crypto::{GCM_TAG_LEN, SessionCipher};
use bytes::{Buf, BufMut, BytesMut};
use std::fmt;
use std::io::{Error, ErrorKind};
use tokio_util::codec::{Decoder, Encoder};

pub use crate::crypto::ENCRYPTED_MAGIC_BYTE;

pub const MAGIC_BYTE: u8 = 0xAA;
pub const HEADER_SIZE: usize = 12;
pub const MAX_PAYLOAD_SIZE: usize = 16 * 1024;
pub const MAX_FRAME_SIZE: usize = HEADER_SIZE + MAX_PAYLOAD_SIZE;
pub const MIN_ENCRYPTED_LEN: usize = HEADER_SIZE + GCM_TAG_LEN;
pub const MAX_ENCRYPTED_LEN: usize = HEADER_SIZE + MAX_PAYLOAD_SIZE + GCM_TAG_LEN;

pub const CHANNEL_CTRL: u8 = 0x00;
pub const CHANNEL_CLIP_META: u8 = 0x01;
pub const CHANNEL_CLIP_DATA: u8 = 0x02;
pub const CHANNEL_MEDIA_STREAM: u8 = 0x03;
pub const CHANNEL_INPUT_FALLBACK: u8 = 0x04;
pub const CHANNEL_REMOTE_INPUT: u8 = 0x05;
pub const CHANNEL_FILES: u8 = 0x06;
pub const CHANNEL_DOCK: u8 = 0x07;
pub const CHANNEL_CONTINUITY: u8 = 0x08;
pub const CHANNEL_FILE_DROP: u8 = 0x09;

pub const FLAG_START: u16 = 0x0001;
pub const FLAG_END: u16 = 0x0002;
pub const FLAG_ABORT: u16 = 0x0004;
pub const FLAG_URGENT: u16 = 0x0008;
pub const FLAG_ACK_REQ: u16 = 0x0010;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub channel_id: u8,
    pub stream_id: u16,
    pub flags: u16,
    pub sequence_number: u32,
    pub payload: BytesMut,
}

impl Frame {
    pub fn new(
        channel_id: u8,
        stream_id: u16,
        flags: u16,
        sequence_number: u32,
        payload: impl Into<BytesMut>,
    ) -> Self {
        Self {
            channel_id,
            stream_id,
            flags,
            sequence_number,
            payload: payload.into(),
        }
    }

    pub fn ctrl(payload: impl Into<BytesMut>) -> Self {
        Self::new(CHANNEL_CTRL, 0, 0, 0, payload)
    }

    pub fn ctrl_urgent(payload: impl Into<BytesMut>) -> Self {
        Self::new(CHANNEL_CTRL, 0, FLAG_URGENT, 0, payload)
    }
}

#[derive(Default)]
pub struct ProtocolCodec {
    cipher: Option<SessionCipher>,
}

impl fmt::Debug for ProtocolCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtocolCodec")
            .field("encrypted", &self.cipher.is_some())
            .field("cipher", &self.cipher)
            .finish()
    }
}

impl ProtocolCodec {
    pub fn new() -> Self {
        Self { cipher: None }
    }

    pub fn enable_encryption(&mut self, cipher: SessionCipher) {
        self.cipher = Some(cipher);
    }

    pub fn is_encrypted(&self) -> bool {
        self.cipher.is_some()
    }
}

fn decode_raw_frame(src: &mut BytesMut, allow_partial: bool) -> Result<Option<Frame>, Error> {
    if src.is_empty() {
        return if allow_partial {
            Ok(None)
        } else {
            Err(Error::new(ErrorKind::InvalidData, "empty inner frame"))
        };
    }

    if src[0] != MAGIC_BYTE {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("invalid magic byte: 0x{:02x}", src[0]),
        ));
    }

    if src.len() < HEADER_SIZE {
        if !allow_partial {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("truncated inner frame header: {} bytes", src.len()),
            ));
        }
        src.reserve(HEADER_SIZE - src.len());
        return Ok(None);
    }

    let payload_len = u16::from_be_bytes([src[6], src[7]]) as usize;
    if payload_len > MAX_PAYLOAD_SIZE {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("payload length {payload_len} exceeds max {MAX_PAYLOAD_SIZE}"),
        ));
    }

    let total_len = HEADER_SIZE + payload_len;
    if src.len() < total_len {
        if !allow_partial {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "truncated inner frame payload: expected {total_len} bytes, got {}",
                    src.len()
                ),
            ));
        }
        src.reserve(total_len - src.len());
        return Ok(None);
    }

    let channel_id = src[1];
    let stream_id = u16::from_be_bytes([src[2], src[3]]);
    let flags = u16::from_be_bytes([src[4], src[5]]);
    let sequence_number = u32::from_be_bytes([src[8], src[9], src[10], src[11]]);

    src.advance(HEADER_SIZE);
    let payload = src.split_to(payload_len);

    Ok(Some(Frame {
        channel_id,
        stream_id,
        flags,
        sequence_number,
        payload,
    }))
}

fn encode_raw_frame(item: &Frame, dst: &mut BytesMut) -> Result<(), Error> {
    let payload_len = item.payload.len();
    if payload_len > MAX_PAYLOAD_SIZE {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("payload length {payload_len} exceeds max {MAX_PAYLOAD_SIZE}"),
        ));
    }

    dst.reserve(HEADER_SIZE + payload_len);
    dst.put_u8(MAGIC_BYTE);
    dst.put_u8(item.channel_id);
    dst.put_u16(item.stream_id);
    dst.put_u16(item.flags);
    dst.put_u16(payload_len as u16);
    dst.put_u32(item.sequence_number);
    dst.extend_from_slice(&item.payload);
    Ok(())
}

impl Decoder for ProtocolCodec {
    type Item = Frame;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some(cipher) = self.cipher.as_mut() else {
            return decode_raw_frame(src, true);
        };

        if src.is_empty() {
            return Ok(None);
        }

        if src[0] != ENCRYPTED_MAGIC_BYTE {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("invalid encrypted magic byte: 0x{:02x}", src[0]),
            ));
        }

        if src.len() < 3 {
            src.reserve(3 - src.len());
            return Ok(None);
        }

        let ct_len = u16::from_be_bytes([src[1], src[2]]) as usize;
        if !(MIN_ENCRYPTED_LEN..=MAX_ENCRYPTED_LEN).contains(&ct_len) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "encrypted record length {ct_len} out of bounds [{MIN_ENCRYPTED_LEN}, {MAX_ENCRYPTED_LEN}]"
                ),
            ));
        }

        let total_len = 3 + ct_len;
        if src.len() < total_len {
            src.reserve(total_len - src.len());
            return Ok(None);
        }

        src.advance(3);
        let mut ct_buf = src.split_to(ct_len);
        let pt_len = cipher
            .decrypt_in_place(&mut ct_buf)
            .map_err(|err| Error::new(ErrorKind::InvalidData, err))?
            .len();
        ct_buf.truncate(pt_len);

        let frame = decode_raw_frame(&mut ct_buf, false)?
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "missing inner frame"))?;
        if !ct_buf.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "decrypted frame length mismatch: {} trailing bytes",
                    ct_buf.len()
                ),
            ));
        }

        Ok(Some(frame))
    }
}

impl Encoder<Frame> for ProtocolCodec {
    type Error = Error;

    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        let Some(cipher) = self.cipher.as_mut() else {
            return encode_raw_frame(&item, dst);
        };

        let payload_len = item.payload.len();
        if payload_len > MAX_PAYLOAD_SIZE {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("payload length {payload_len} exceeds max {MAX_PAYLOAD_SIZE}"),
            ));
        }

        let ct_len = HEADER_SIZE + payload_len + GCM_TAG_LEN;
        let ct_len_u16 = u16::try_from(ct_len)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "encrypted frame length overflow"))?;

        let start = dst.len();
        dst.reserve(3 + ct_len);
        dst.put_u8(ENCRYPTED_MAGIC_BYTE);
        dst.put_u16(ct_len_u16);

        let pt_start = dst.len();
        if let Err(err) = encode_raw_frame(&item, dst) {
            dst.truncate(start);
            return Err(err);
        }

        let tag = match cipher.seal_in_place_separate_tag(&mut dst[pt_start..]) {
            Ok(tag) => tag,
            Err(err) => {
                dst.truncate(start);
                return Err(Error::new(ErrorKind::InvalidData, err));
            }
        };
        dst.extend_from_slice(&tag);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::SessionKeys;

    #[test]
    fn frame_roundtrip_and_zero_copy_split() {
        let mut codec = ProtocolCodec::new();
        let original = Frame::new(
            CHANNEL_CLIP_DATA,
            42,
            FLAG_START | FLAG_URGENT,
            7,
            BytesMut::from(&b"hello-world"[..]),
        );

        let mut wire = BytesMut::new();
        codec.encode(original.clone(), &mut wire).unwrap();

        assert_eq!(wire.len(), HEADER_SIZE + 11);
        assert_eq!(wire[0], MAGIC_BYTE);
        assert_eq!(wire[1], CHANNEL_CLIP_DATA);
        assert_eq!(&wire[2..4], &42u16.to_be_bytes());
        assert_eq!(&wire[4..6], &(FLAG_START | FLAG_URGENT).to_be_bytes());
        assert_eq!(&wire[6..8], &11u16.to_be_bytes());
        assert_eq!(&wire[8..12], &7u32.to_be_bytes());

        // Partial read returns None until full frame arrives
        let mut partial = wire.split_to(8);
        assert!(codec.decode(&mut partial).unwrap().is_none());
        partial.extend_from_slice(&wire);

        let decoded = codec.decode(&mut partial).unwrap().unwrap();
        assert_eq!(decoded, original);
        assert!(partial.is_empty());
    }

    #[test]
    fn reject_invalid_magic_immediately() {
        let mut codec = ProtocolCodec::new();
        let mut bad = BytesMut::from(&[0xABu8][..]);
        let err = codec.decode(&mut bad).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn reject_oversized_payload_before_allocating() {
        let mut codec = ProtocolCodec::new();
        let mut bad = BytesMut::with_capacity(HEADER_SIZE);
        bad.put_u8(MAGIC_BYTE);
        bad.put_u8(CHANNEL_CLIP_DATA);
        bad.put_u16(1);
        bad.put_u16(0);
        bad.put_u16((MAX_PAYLOAD_SIZE + 1) as u16);
        bad.put_u32(0);

        let err = codec.decode(&mut bad).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn reject_oversized_encode() {
        let mut codec = ProtocolCodec::new();
        let frame = Frame::new(
            CHANNEL_MEDIA_STREAM,
            1,
            0,
            0,
            BytesMut::from(vec![0u8; MAX_PAYLOAD_SIZE + 1].as_slice()),
        );
        let mut out = BytesMut::new();
        let err = codec.encode(frame, &mut out).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn max_payload_size_boundary_succeeds() {
        let mut codec = ProtocolCodec::new();
        let payload = vec![0x5Au8; MAX_PAYLOAD_SIZE];
        let frame = Frame::new(CHANNEL_CLIP_DATA, 0xFFFF, FLAG_END, u32::MAX, payload.as_slice());
        let mut wire = BytesMut::new();
        codec.encode(frame.clone(), &mut wire).unwrap();
        let decoded = codec.decode(&mut wire).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn decode_multiple_concatenated_frames_zero_copy() {
        let mut codec = ProtocolCodec::new();
        let f1 = Frame::ctrl(BytesMut::from(&[0x05u8, 0x00u8][..]));
        let f2 = Frame::new(CHANNEL_MEDIA_STREAM, 3, FLAG_START, 0, BytesMut::from(&b"nal1"[..]));
        let f3 = Frame::new(CHANNEL_MEDIA_STREAM, 3, FLAG_END, 1, BytesMut::from(&b"nal2"[..]));

        let mut wire = BytesMut::new();
        codec.encode(f1.clone(), &mut wire).unwrap();
        codec.encode(f2.clone(), &mut wire).unwrap();
        codec.encode(f3.clone(), &mut wire).unwrap();

        assert_eq!(codec.decode(&mut wire).unwrap(), Some(f1));
        assert_eq!(codec.decode(&mut wire).unwrap(), Some(f2));
        assert_eq!(codec.decode(&mut wire).unwrap(), Some(f3));
        assert_eq!(codec.decode(&mut wire).unwrap(), None);
    }

    fn test_codec_pair() -> (ProtocolCodec, ProtocolCodec, SessionKeys) {
        let keys = SessionKeys::derive(&[0x31; 32], &[0x79; 32]).unwrap();
        let mut client = ProtocolCodec::new();
        let mut server = ProtocolCodec::new();
        assert!(!client.is_encrypted());
        assert!(!server.is_encrypted());
        client.enable_encryption(SessionCipher::from_client_keys(&keys));
        server.enable_encryption(SessionCipher::from_server_keys(&keys));
        assert!(client.is_encrypted());
        assert!(server.is_encrypted());
        (client, server, keys)
    }

    #[test]
    fn encrypted_roundtrip_including_empty_and_max_payload() {
        let (mut client, mut server, _) = test_codec_pair();

        let frames = vec![
            Frame::ctrl(BytesMut::new()),
            Frame::new(
                CHANNEL_DOCK,
                0x8001,
                FLAG_START | FLAG_END,
                0,
                BytesMut::from(&b"encrypted-dock-payload"[..]),
            ),
            Frame::new(
                CHANNEL_CLIP_DATA,
                0xFFFF,
                FLAG_END,
                u32::MAX,
                BytesMut::from(vec![0xC3u8; MAX_PAYLOAD_SIZE].as_slice()),
            ),
        ];

        let mut wire = BytesMut::new();
        for f in &frames {
            let before = wire.len();
            client.encode(f.clone(), &mut wire).unwrap();
            assert_eq!(wire[before], ENCRYPTED_MAGIC_BYTE);
            let ct_len = u16::from_be_bytes([wire[before + 1], wire[before + 2]]) as usize;
            assert_eq!(ct_len, HEADER_SIZE + f.payload.len() + GCM_TAG_LEN);
        }

        for expected in frames {
            assert_eq!(server.decode(&mut wire).unwrap(), Some(expected));
        }
        assert_eq!(server.decode(&mut wire).unwrap(), None);
    }

    #[test]
    fn encrypted_partial_read_streaming_decrypt() {
        let (mut client, mut server, _) = test_codec_pair();
        let frame = Frame::new(
            CHANNEL_MEDIA_STREAM,
            11,
            FLAG_URGENT,
            99,
            BytesMut::from(&b"streaming-chunk-payload"[..]),
        );

        let mut full = BytesMut::new();
        client.encode(frame.clone(), &mut full).unwrap();

        let mut incoming = BytesMut::new();
        for byte in &full[..full.len() - 1] {
            incoming.put_u8(*byte);
            assert_eq!(server.decode(&mut incoming).unwrap(), None);
        }
        incoming.put_u8(*full.last().unwrap());
        assert_eq!(server.decode(&mut incoming).unwrap(), Some(frame));
        assert!(incoming.is_empty());
    }

    #[test]
    fn reject_plaintext_when_encrypted() {
        let (_, mut encrypted_receiver, _) = test_codec_pair();
        let mut plain_sender = ProtocolCodec::new();
        let mut wire = BytesMut::new();
        plain_sender
            .encode(Frame::ctrl(BytesMut::from(&[0x02u8][..])), &mut wire)
            .unwrap();
        assert_eq!(wire[0], MAGIC_BYTE);

        let err = encrypted_receiver.decode(&mut wire).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn reject_tampered_encrypted_record_and_inner_frame_mismatch() {
        let (mut client, mut server, keys) = test_codec_pair();
        let frame = Frame::ctrl(BytesMut::from(&b"hello"[..]));
        let mut wire = BytesMut::new();
        client.encode(frame, &mut wire).unwrap();

        // Tamper ciphertext
        let mut bad_ct = wire.clone();
        bad_ct[5] ^= 0x01;
        assert_eq!(
            server.decode(&mut bad_ct).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        // Tamper GCM tag
        let mut bad_tag = wire.clone();
        let last = bad_tag.len() - 1;
        bad_tag[last] ^= 0xFF;
        assert_eq!(
            server.decode(&mut bad_tag).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        // Encrypt inner frame with bad magic (0x00 instead of 0xAA)
        let mut raw_c = SessionCipher::from_client_keys(&keys);
        let mut srv_bad_inner = ProtocolCodec::new();
        srv_bad_inner.enable_encryption(SessionCipher::from_server_keys(&keys));
        let mut bad_inner_pt = vec![0u8; HEADER_SIZE];
        bad_inner_pt[0] = 0x99;
        let rec_bad_magic = raw_c.encrypt_record(&bad_inner_pt).unwrap();
        let mut buf_bad_magic = BytesMut::from(rec_bad_magic.as_slice());
        assert_eq!(
            srv_bad_inner.decode(&mut buf_bad_magic).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        // Encrypt inner frame where plaintext has trailing bytes beyond header+payload_len
        let mut trailing_pt = BytesMut::new();
        encode_raw_frame(&Frame::ctrl(BytesMut::from(&b"hi"[..])), &mut trailing_pt).unwrap();
        trailing_pt.put_u8(0xEE);
        let rec_trailing = raw_c.encrypt_record(&trailing_pt).unwrap();
        let mut buf_trailing = BytesMut::from(rec_trailing.as_slice());
        assert_eq!(
            srv_bad_inner.decode(&mut buf_trailing).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn reject_oversized_and_undersized_encrypted_length_before_alloc() {
        let (_, mut server, _) = test_codec_pair();

        // Too small (< MIN_ENCRYPTED_LEN = 28)
        let mut too_small = BytesMut::with_capacity(3);
        too_small.put_u8(ENCRYPTED_MAGIC_BYTE);
        too_small.put_u16((MIN_ENCRYPTED_LEN - 1) as u16);
        let cap_before = too_small.capacity();
        assert_eq!(
            server.decode(&mut too_small).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(too_small.capacity(), cap_before);

        // Too large (> MAX_ENCRYPTED_LEN = 16412)
        let mut too_large = BytesMut::with_capacity(3);
        too_large.put_u8(ENCRYPTED_MAGIC_BYTE);
        too_large.put_u16((MAX_ENCRYPTED_LEN + 1) as u16);
        let cap_before = too_large.capacity();
        assert_eq!(
            server.decode(&mut too_large).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(too_large.capacity(), cap_before);
    }

    #[test]
    fn continuity_channel_frame_roundtrip() {
        assert_eq!(CHANNEL_CONTINUITY, 0x08);
        let frame = Frame::new(
            CHANNEL_CONTINUITY,
            0x4001,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(&b"\x01{\"key\":\"notif-1\"}"[..]),
        );

        let mut plain = ProtocolCodec::new();
        let mut plain_wire = BytesMut::new();
        plain.encode(frame.clone(), &mut plain_wire).unwrap();
        assert_eq!(plain_wire[1], CHANNEL_CONTINUITY);
        assert_eq!(plain.decode(&mut plain_wire).unwrap(), Some(frame.clone()));

        let (mut client, mut server, _) = test_codec_pair();
        let mut enc_wire = BytesMut::new();
        client.encode(frame.clone(), &mut enc_wire).unwrap();
        assert_eq!(server.decode(&mut enc_wire).unwrap(), Some(frame));
    }

    #[test]
    fn file_drop_channel_frame_roundtrip() {
        assert_eq!(CHANNEL_FILE_DROP, 0x09);
        let frame = Frame::new(
            CHANNEL_FILE_DROP,
            0x1001,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(&b"\x00\x20{\"name\":\"a.bin\",\"size\":4}data"[..]),
        );

        let mut plain = ProtocolCodec::new();
        let mut plain_wire = BytesMut::new();
        plain.encode(frame.clone(), &mut plain_wire).unwrap();
        assert_eq!(plain_wire[1], CHANNEL_FILE_DROP);
        assert_eq!(plain.decode(&mut plain_wire).unwrap(), Some(frame.clone()));

        let (mut client, mut server, _) = test_codec_pair();
        let mut enc_wire = BytesMut::new();
        client.encode(frame.clone(), &mut enc_wire).unwrap();
        assert_eq!(server.decode(&mut enc_wire).unwrap(), Some(frame));
    }
}

use bytes::{BufMut, BytesMut};
use thiserror::Error;

pub const MSG_CREDIT_GRANT: u8 = 0x01;
pub const MSG_HEARTBEAT: u8 = 0x02;
pub const MSG_AUTH_CHALLENGE: u8 = 0x03;
pub const MSG_AUTH_RESPONSE: u8 = 0x04;
pub const MSG_AUTH_RESULT: u8 = 0x05;
pub const MSG_AUTH_SERVER_HELLO: u8 = 0x06;
pub const MSG_AUTH_CLIENT_FINISH: u8 = 0x07;
pub const MSG_AUTH_SERVER_FINISH: u8 = 0x08;
pub const MSG_STREAM_REQ: u8 = 0x10;
pub const MSG_STREAM_ACK: u8 = 0x11;
pub const MSG_STREAM_STOP: u8 = 0x12;
pub const MSG_STREAM_STOPPED: u8 = 0x13;
pub const MSG_STREAM_KEYFRAME_REQ: u8 = 0x14;
pub const MSG_ACK: u8 = 0x20;
pub const MSG_DEVICE_STATUS: u8 = 0x30;

pub const HEARTBEAT_PING: u8 = 0x01;
pub const HEARTBEAT_PONG: u8 = 0x02;

pub const AUTH_OK: u8 = 0x00;
pub const AUTH_REJECTED: u8 = 0x01;

pub const CODEC_H264: u8 = 0x01;
pub const CODEC_H265: u8 = 0x02;

pub const INPUT_MOUSE_REL: u8 = 0x01;
pub const INPUT_MOUSE_BTN: u8 = 0x02;
pub const INPUT_KEY_EVENT: u8 = 0x03;

pub const REMOTE_TOUCH: u8 = 0x01;
pub const REMOTE_SCROLL: u8 = 0x02;
pub const REMOTE_KEY: u8 = 0x03;
pub const REMOTE_TEXT: u8 = 0x04;
pub const REMOTE_POINTER: u8 = 0x05;

pub const FS_OP_STATFS: u8 = 0x01;
pub const FS_OP_GETATTR: u8 = 0x02;
pub const FS_OP_READDIR: u8 = 0x03;
pub const FS_OP_READ: u8 = 0x04;
pub const FS_OP_WRITE: u8 = 0x05;
pub const FS_OP_CREATE: u8 = 0x06;
pub const FS_OP_TRUNCATE: u8 = 0x07;
pub const FS_OP_MKDIR: u8 = 0x08;
pub const FS_OP_UNLINK: u8 = 0x09;
pub const FS_OP_RMDIR: u8 = 0x0A;
pub const FS_OP_RENAME: u8 = 0x0B;

pub const DOCK_LIST_REQ: u8 = 0x01;
pub const DOCK_ICON_REQ: u8 = 0x02;
pub const DOCK_LAUNCH_REQ: u8 = 0x03;
pub const DOCK_PIN_SET: u8 = 0x04;
pub const DOCK_SYSTEM_ACTION: u8 = 0x05;
pub const DOCK_SNAPSHOT: u8 = 0x81;
pub const DOCK_ICON_RESP: u8 = 0x82;
pub const DOCK_LAUNCH_ACK: u8 = 0x83;
pub const DOCK_RUNTIME_UPDATE: u8 = 0x84;
pub const DOCK_MEDIA_SPECTRUM: u8 = 0x85;

// Continuity channel (0x08) opcodes: [op: u8, utf8_json_bytes...]
pub const CONT_NOTIF_POSTED: u8 = 0x01;
pub const CONT_NOTIF_REMOVED: u8 = 0x02;
pub const CONT_NOTIF_SNAPSHOT: u8 = 0x03;
pub const CONT_HANDOFF_FROM_PHONE: u8 = 0x04;
pub const CONT_PHONE_MEDIA_STATE: u8 = 0x05;
pub const CONT_FIND_PHONE_STATE: u8 = 0x06;

pub const CONT_NOTIF_DISMISS: u8 = 0x81;
pub const CONT_NOTIF_REPLY: u8 = 0x82;
pub const CONT_NOTIF_ACTION: u8 = 0x83;
pub const CONT_HANDOFF_TO_PHONE: u8 = 0x84;
pub const CONT_FIND_PHONE: u8 = 0x85;
pub const CONT_PHONE_MEDIA_CONTROL: u8 = 0x86;
pub const CONT_NOTIF_SYNC_REQ: u8 = 0x87;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MessageError {
    #[error("invalid control message length")]
    InvalidLength,
    #[error("unknown message type: 0x{0:02x}")]
    UnknownType(u8),
    #[error("invalid utf-8 in metadata")]
    InvalidUtf8,
    #[error("invalid message field")]
    InvalidField,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LinkStatus {
    Idle = 0x00,
    Starting = 0x01,
    Active = 0x02,
    ErrUnknown = 0x80,
    ErrShizukuUnavailable = 0x81,
    ErrProvisioningFailed = 0x82,
    ErrWifiHardware = 0x83,
    ErrAssociationTimeout = 0x84,
}

impl LinkStatus {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for LinkStatus {
    type Error = MessageError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Idle),
            0x01 => Ok(Self::Starting),
            0x02 => Ok(Self::Active),
            0x80 => Ok(Self::ErrUnknown),
            0x81 => Ok(Self::ErrShizukuUnavailable),
            0x82 => Ok(Self::ErrProvisioningFailed),
            0x83 => Ok(Self::ErrWifiHardware),
            0x84 => Ok(Self::ErrAssociationTimeout),
            _ => Err(MessageError::InvalidField),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAuthProof {
    pub server_pubkey: [u8; 32],
    pub server_signature: [u8; 64],
    pub server_verify_mac: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    CreditGrant {
        target_channel: u8,
        credits_granted: u16,
        cumulative_bytes_consumed: u32,
    },
    Heartbeat {
        is_pong: bool,
        timestamp_ms: u32,
    },
    AuthChallenge {
        nonce: [u8; 32],
    },
    AuthResponse {
        pubkey: [u8; 32],
        signature: [u8; 64],
    },
    AuthResult {
        ok: bool,
    },
    AuthServerHello {
        server_nonce: [u8; 32],
        server_ephemeral_pubkey: [u8; 65],
    },
    AuthClientFinish {
        client_nonce: [u8; 32],
        client_ephemeral_pubkey: [u8; 65],
        client_pubkey: [u8; 32],
        client_signature: [u8; 64],
    },
    AuthServerFinish {
        accepted: Option<ServerAuthProof>,
    },
    StreamReq {
        max_fps: u16,
        bitrate_mbps: u8,
        codec: u8,
    },
    StreamAck {
        status: u8,
        width: u16,
        height: u16,
    },
    StreamStop,
    StreamStopped,
    StreamKeyframeReq,
    Ack {
        stream_id: u16,
        sequence_number: u32,
    },
    DeviceStatus {
        battery_pct: u8,
        charging: bool,
        tethering: bool,
        hid_connected: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamStartMeta {
    pub total_len: u64,
    pub mime: String,
    pub initial_data: BytesMut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDropStartMeta {
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub initial_data: BytesMut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFallbackEvent {
    MouseRel { dx: i16, dy: i16, wheel: i8 },
    MouseBtn { button: u8, pressed: bool },
    KeyEvent { linux_keycode: u16, pressed: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteInputEvent {
    Touch {
        action: u8,
        pointer_id: u8,
        buttons: u8,
        x_norm: u16,
        y_norm: u16,
    },
    Scroll {
        x_norm: u16,
        y_norm: u16,
        h_scroll: i16,
        v_scroll: i16,
    },
    Key {
        action: u8,
        keycode: u16,
        metastate: u32,
        repeat: u16,
    },
    Text {
        text: String,
    },
    Pointer {
        action: u8,
        buttons: u8,
        x_norm: u16,
        y_norm: u16,
        vscroll: i8,
    },
}

fn copy_fixed<const N: usize>(slice: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(slice);
    out
}

impl ControlMessage {
    pub fn encode(&self) -> BytesMut {
        let mut buf = BytesMut::new();
        match self {
            Self::CreditGrant {
                target_channel,
                credits_granted,
                cumulative_bytes_consumed,
            } => {
                buf.reserve(8);
                buf.put_u8(MSG_CREDIT_GRANT);
                buf.put_u8(*target_channel);
                buf.put_u16(*credits_granted);
                buf.put_u32(*cumulative_bytes_consumed);
            }
            Self::Heartbeat {
                is_pong,
                timestamp_ms,
            } => {
                buf.reserve(8);
                buf.put_u8(MSG_HEARTBEAT);
                buf.put_u8(if *is_pong { HEARTBEAT_PONG } else { HEARTBEAT_PING });
                buf.put_u16(0);
                buf.put_u32(*timestamp_ms);
            }
            Self::AuthChallenge { nonce } => {
                buf.reserve(33);
                buf.put_u8(MSG_AUTH_CHALLENGE);
                buf.extend_from_slice(nonce);
            }
            Self::AuthResponse { pubkey, signature } => {
                buf.reserve(97);
                buf.put_u8(MSG_AUTH_RESPONSE);
                buf.extend_from_slice(pubkey);
                buf.extend_from_slice(signature);
            }
            Self::AuthResult { ok } => {
                buf.reserve(2);
                buf.put_u8(MSG_AUTH_RESULT);
                buf.put_u8(if *ok { AUTH_OK } else { AUTH_REJECTED });
            }
            Self::AuthServerHello {
                server_nonce,
                server_ephemeral_pubkey,
            } => {
                buf.reserve(98);
                buf.put_u8(MSG_AUTH_SERVER_HELLO);
                buf.extend_from_slice(server_nonce);
                buf.extend_from_slice(server_ephemeral_pubkey);
            }
            Self::AuthClientFinish {
                client_nonce,
                client_ephemeral_pubkey,
                client_pubkey,
                client_signature,
            } => {
                buf.reserve(194);
                buf.put_u8(MSG_AUTH_CLIENT_FINISH);
                buf.extend_from_slice(client_nonce);
                buf.extend_from_slice(client_ephemeral_pubkey);
                buf.extend_from_slice(client_pubkey);
                buf.extend_from_slice(client_signature);
            }
            Self::AuthServerFinish { accepted } => match accepted {
                Some(proof) => {
                    buf.reserve(130);
                    buf.put_u8(MSG_AUTH_SERVER_FINISH);
                    buf.put_u8(AUTH_OK);
                    buf.extend_from_slice(&proof.server_pubkey);
                    buf.extend_from_slice(&proof.server_signature);
                    buf.extend_from_slice(&proof.server_verify_mac);
                }
                None => {
                    buf.reserve(2);
                    buf.put_u8(MSG_AUTH_SERVER_FINISH);
                    buf.put_u8(AUTH_REJECTED);
                }
            },
            Self::StreamReq {
                max_fps,
                bitrate_mbps,
                codec,
            } => {
                buf.reserve(5);
                buf.put_u8(MSG_STREAM_REQ);
                buf.put_u16(*max_fps);
                buf.put_u8(*bitrate_mbps);
                buf.put_u8(*codec);
            }
            Self::StreamAck {
                status,
                width,
                height,
            } => {
                buf.reserve(6);
                buf.put_u8(MSG_STREAM_ACK);
                buf.put_u8(*status);
                buf.put_u16(*width);
                buf.put_u16(*height);
            }
            Self::StreamStop => {
                buf.reserve(1);
                buf.put_u8(MSG_STREAM_STOP);
            }
            Self::StreamStopped => {
                buf.reserve(1);
                buf.put_u8(MSG_STREAM_STOPPED);
            }
            Self::StreamKeyframeReq => {
                buf.reserve(1);
                buf.put_u8(MSG_STREAM_KEYFRAME_REQ);
            }
            Self::Ack {
                stream_id,
                sequence_number,
            } => {
                buf.reserve(7);
                buf.put_u8(MSG_ACK);
                buf.put_u16(*stream_id);
                buf.put_u32(*sequence_number);
            }
            Self::DeviceStatus {
                battery_pct,
                charging,
                tethering,
                hid_connected,
            } => {
                buf.reserve(5);
                buf.put_u8(MSG_DEVICE_STATUS);
                buf.put_u8(*battery_pct);
                buf.put_u8(u8::from(*charging));
                buf.put_u8(u8::from(*tethering));
                buf.put_u8(u8::from(*hid_connected));
            }
        }
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        if buf.is_empty() {
            return Err(MessageError::InvalidLength);
        }

        match buf[0] {
            MSG_CREDIT_GRANT => {
                if buf.len() != 8 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::CreditGrant {
                    target_channel: buf[1],
                    credits_granted: u16::from_be_bytes([buf[2], buf[3]]),
                    cumulative_bytes_consumed: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                })
            }
            MSG_HEARTBEAT => {
                if buf.len() != 8 {
                    return Err(MessageError::InvalidLength);
                }
                let is_pong = match buf[1] {
                    HEARTBEAT_PING => false,
                    HEARTBEAT_PONG => true,
                    _ => return Err(MessageError::InvalidField),
                };
                Ok(Self::Heartbeat {
                    is_pong,
                    timestamp_ms: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                })
            }
            MSG_AUTH_CHALLENGE => {
                if buf.len() != 33 {
                    return Err(MessageError::InvalidLength);
                }
                let mut nonce = [0u8; 32];
                nonce.copy_from_slice(&buf[1..33]);
                Ok(Self::AuthChallenge { nonce })
            }
            MSG_AUTH_RESPONSE => {
                if buf.len() != 97 {
                    return Err(MessageError::InvalidLength);
                }
                let mut pubkey = [0u8; 32];
                let mut signature = [0u8; 64];
                pubkey.copy_from_slice(&buf[1..33]);
                signature.copy_from_slice(&buf[33..97]);
                Ok(Self::AuthResponse { pubkey, signature })
            }
            MSG_AUTH_RESULT => {
                if buf.len() != 2 {
                    return Err(MessageError::InvalidLength);
                }
                let ok = match buf[1] {
                    AUTH_OK => true,
                    AUTH_REJECTED => false,
                    _ => return Err(MessageError::InvalidField),
                };
                Ok(Self::AuthResult { ok })
            }
            MSG_AUTH_SERVER_HELLO => {
                if buf.len() != 98 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::AuthServerHello {
                    server_nonce: copy_fixed(&buf[1..33]),
                    server_ephemeral_pubkey: copy_fixed(&buf[33..98]),
                })
            }
            MSG_AUTH_CLIENT_FINISH => {
                if buf.len() != 194 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::AuthClientFinish {
                    client_nonce: copy_fixed(&buf[1..33]),
                    client_ephemeral_pubkey: copy_fixed(&buf[33..98]),
                    client_pubkey: copy_fixed(&buf[98..130]),
                    client_signature: copy_fixed(&buf[130..194]),
                })
            }
            MSG_AUTH_SERVER_FINISH => {
                if buf.len() < 2 {
                    return Err(MessageError::InvalidLength);
                }
                match buf[1] {
                    AUTH_OK => {
                        if buf.len() != 130 {
                            return Err(MessageError::InvalidLength);
                        }
                        Ok(Self::AuthServerFinish {
                            accepted: Some(ServerAuthProof {
                                server_pubkey: copy_fixed(&buf[2..34]),
                                server_signature: copy_fixed(&buf[34..98]),
                                server_verify_mac: copy_fixed(&buf[98..130]),
                            }),
                        })
                    }
                    AUTH_REJECTED => {
                        if buf.len() != 2 {
                            return Err(MessageError::InvalidLength);
                        }
                        Ok(Self::AuthServerFinish { accepted: None })
                    }
                    _ => Err(MessageError::InvalidField),
                }
            }
            MSG_STREAM_REQ => {
                if buf.len() != 5 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::StreamReq {
                    max_fps: u16::from_be_bytes([buf[1], buf[2]]),
                    bitrate_mbps: buf[3],
                    codec: buf[4],
                })
            }
            MSG_STREAM_ACK => {
                if buf.len() != 6 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::StreamAck {
                    status: buf[1],
                    width: u16::from_be_bytes([buf[2], buf[3]]),
                    height: u16::from_be_bytes([buf[4], buf[5]]),
                })
            }
            MSG_STREAM_STOP => {
                if buf.len() != 1 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::StreamStop)
            }
            MSG_STREAM_STOPPED => {
                if buf.len() != 1 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::StreamStopped)
            }
            MSG_STREAM_KEYFRAME_REQ => {
                if buf.len() != 1 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::StreamKeyframeReq)
            }
            MSG_ACK => {
                if buf.len() != 7 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::Ack {
                    stream_id: u16::from_be_bytes([buf[1], buf[2]]),
                    sequence_number: u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]),
                })
            }
            MSG_DEVICE_STATUS => {
                if buf.len() != 5 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::DeviceStatus {
                    battery_pct: buf[1],
                    charging: buf[2] != 0,
                    tethering: buf[3] != 0,
                    hid_connected: buf[4] != 0,
                })
            }
            other => Err(MessageError::UnknownType(other)),
        }
    }
}

impl StreamStartMeta {
    pub fn encode(&self) -> Result<BytesMut, MessageError> {
        let mime_bytes = self.mime.as_bytes();
        let mime_len = u16::try_from(mime_bytes.len()).map_err(|_| MessageError::InvalidLength)?;
        let mut buf = BytesMut::with_capacity(10 + mime_bytes.len() + self.initial_data.len());
        buf.put_u64(self.total_len);
        buf.put_u16(mime_len);
        buf.extend_from_slice(mime_bytes);
        buf.extend_from_slice(&self.initial_data);
        Ok(buf)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        if buf.len() < 10 {
            return Err(MessageError::InvalidLength);
        }
        let total_len = u64::from_be_bytes(buf[0..8].try_into().unwrap());
        let mime_len = u16::from_be_bytes([buf[8], buf[9]]) as usize;
        if buf.len() - 10 < mime_len {
            return Err(MessageError::InvalidLength);
        }
        let mime = std::str::from_utf8(&buf[10..10 + mime_len])
            .map_err(|_| MessageError::InvalidUtf8)?
            .to_owned();
        let initial_data = BytesMut::from(&buf[10 + mime_len..]);
        Ok(Self {
            total_len,
            mime,
            initial_data,
        })
    }
}

const MAX_FILE_DROP_META_LEN: usize = 4096;
const DEFAULT_FILE_DROP_MIME: &str = "application/octet-stream";
const MAX_JSON_SKIP_DEPTH: usize = 32;

fn push_json_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), MessageError> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(MessageError::InvalidField)
        }
    }

    fn parse_hex_u16(&mut self) -> Result<u16, MessageError> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or(MessageError::InvalidField)?;
        let mut val: u16 = 0;
        for &b in slice {
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(MessageError::InvalidField),
            };
            val = (val << 4) | digit;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, MessageError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        loop {
            let &b = self
                .bytes
                .get(self.pos)
                .ok_or(MessageError::InvalidField)?;
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(MessageError::InvalidField);
            }
            if b == b'\\' {
                self.pos += 1;
                let &esc = self
                    .bytes
                    .get(self.pos)
                    .ok_or(MessageError::InvalidField)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex_u16()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(MessageError::InvalidField);
                            }
                            self.pos += 2;
                            let low = self.parse_hex_u16()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(MessageError::InvalidField);
                            }
                            let cp = 0x10000
                                + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp).ok_or(MessageError::InvalidField)?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(MessageError::InvalidField);
                        } else {
                            let ch =
                                char::from_u32(code as u32).ok_or(MessageError::InvalidField)?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(MessageError::InvalidField),
                }
            } else if b < 0x80 {
                self.pos += 1;
                out.push(b as char);
            } else {
                let ch = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or(MessageError::InvalidUtf8)?;
                self.pos += ch.len_utf8();
                out.push(ch);
            }
        }
    }

    fn parse_u64(&mut self) -> Result<u64, MessageError> {
        let first = self.peek().ok_or(MessageError::InvalidField)?;
        if !first.is_ascii_digit() {
            return Err(MessageError::InvalidField);
        }
        if first == b'0' {
            self.pos += 1;
            if matches!(
                self.peek(),
                Some(b'0'..=b'9' | b'.' | b'e' | b'E')
            ) {
                return Err(MessageError::InvalidField);
            }
            return Ok(0);
        }
        let mut val: u64 = 0;
        while let Some(d) = self.peek().filter(u8::is_ascii_digit) {
            val = val
                .checked_mul(10)
                .and_then(|v| v.checked_add((d - b'0') as u64))
                .ok_or(MessageError::InvalidField)?;
            self.pos += 1;
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return Err(MessageError::InvalidField);
        }
        Ok(val)
    }

    fn skip_literal(&mut self, lit: &[u8]) -> Result<(), MessageError> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(MessageError::InvalidField)
        }
    }

    fn skip_number(&mut self) -> Result<(), MessageError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(MessageError::InvalidField),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(MessageError::InvalidField);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(MessageError::InvalidField);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), MessageError> {
        if depth > MAX_JSON_SKIP_DEPTH {
            return Err(MessageError::InvalidField);
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(|_| ()),
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(MessageError::InvalidField),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(MessageError::InvalidField),
                    }
                }
            }
            Some(b't') => self.skip_literal(b"true"),
            Some(b'f') => self.skip_literal(b"false"),
            Some(b'n') => self.skip_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.skip_number(),
            _ => Err(MessageError::InvalidField),
        }
    }
}

impl FileDropStartMeta {
    pub fn encode_into(&self) -> Result<BytesMut, MessageError> {
        if self.name.is_empty() {
            return Err(MessageError::InvalidField);
        }
        let mime = if self.mime.is_empty() {
            DEFAULT_FILE_DROP_MIME
        } else {
            self.mime.as_str()
        };

        let mut json = String::with_capacity(64 + self.name.len() + mime.len());
        json.push_str("{\"name\":");
        push_json_escaped_str(&mut json, &self.name);
        json.push_str(",\"mime\":");
        push_json_escaped_str(&mut json, mime);
        json.push_str(",\"size\":");
        use std::fmt::Write as _;
        let _ = write!(json, "{}}}", self.size);

        let meta_bytes = json.as_bytes();
        if meta_bytes.len() < 2 || meta_bytes.len() > MAX_FILE_DROP_META_LEN {
            return Err(MessageError::InvalidLength);
        }
        if 2 + meta_bytes.len() + self.initial_data.len() > crate::codec::MAX_PAYLOAD_SIZE {
            return Err(MessageError::InvalidLength);
        }

        let mut buf = BytesMut::with_capacity(2 + meta_bytes.len() + self.initial_data.len());
        buf.put_u16(meta_bytes.len() as u16);
        buf.extend_from_slice(meta_bytes);
        buf.extend_from_slice(&self.initial_data);
        Ok(buf)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        if buf.len() < 2 {
            return Err(MessageError::InvalidLength);
        }
        let meta_len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
        if !(2..=MAX_FILE_DROP_META_LEN).contains(&meta_len) {
            return Err(MessageError::InvalidLength);
        }
        if buf.len() < 2 + meta_len {
            return Err(MessageError::InvalidLength);
        }

        let json_str =
            std::str::from_utf8(&buf[2..2 + meta_len]).map_err(|_| MessageError::InvalidUtf8)?;
        let mut parser = JsonParser::new(json_str);
        parser.skip_ws();
        parser.expect_byte(b'{')?;
        parser.skip_ws();

        let mut name: Option<String> = None;
        let mut mime: Option<String> = None;
        let mut size: Option<u64> = None;

        if parser.peek() == Some(b'}') {
            parser.pos += 1;
        } else {
            loop {
                parser.skip_ws();
                let key = parser.parse_string()?;
                parser.skip_ws();
                parser.expect_byte(b':')?;
                parser.skip_ws();
                match key.as_str() {
                    "name" => name = Some(parser.parse_string()?),
                    "mime" => {
                        if parser.peek() == Some(b'n') {
                            parser.skip_literal(b"null")?;
                            mime = Some(String::new());
                        } else {
                            mime = Some(parser.parse_string()?);
                        }
                    }
                    "size" => size = Some(parser.parse_u64()?),
                    _ => parser.skip_value(0)?,
                }
                parser.skip_ws();
                match parser.peek() {
                    Some(b',') => parser.pos += 1,
                    Some(b'}') => {
                        parser.pos += 1;
                        break;
                    }
                    _ => return Err(MessageError::InvalidField),
                }
            }
        }

        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(MessageError::InvalidField);
        }

        let name = name
            .filter(|n| !n.is_empty())
            .ok_or(MessageError::InvalidField)?;
        let size = size.ok_or(MessageError::InvalidField)?;
        let mime = mime
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| DEFAULT_FILE_DROP_MIME.to_owned());
        let initial_data = BytesMut::from(&buf[2 + meta_len..]);

        Ok(Self {
            name,
            mime,
            size,
            initial_data,
        })
    }
}

impl InputFallbackEvent {
    pub fn encode(&self) -> BytesMut {
        let mut buf = BytesMut::new();
        match self {
            Self::MouseRel { dx, dy, wheel } => {
                buf.reserve(6);
                buf.put_u8(INPUT_MOUSE_REL);
                buf.put_i16(*dx);
                buf.put_i16(*dy);
                buf.put_i8(*wheel);
            }
            Self::MouseBtn { button, pressed } => {
                buf.reserve(3);
                buf.put_u8(INPUT_MOUSE_BTN);
                buf.put_u8(*button);
                buf.put_u8(u8::from(*pressed));
            }
            Self::KeyEvent {
                linux_keycode,
                pressed,
            } => {
                buf.reserve(4);
                buf.put_u8(INPUT_KEY_EVENT);
                buf.put_u16(*linux_keycode);
                buf.put_u8(u8::from(*pressed));
            }
        }
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        if buf.is_empty() {
            return Err(MessageError::InvalidLength);
        }

        match buf[0] {
            INPUT_MOUSE_REL => {
                if buf.len() != 6 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::MouseRel {
                    dx: i16::from_be_bytes([buf[1], buf[2]]),
                    dy: i16::from_be_bytes([buf[3], buf[4]]),
                    wheel: buf[5] as i8,
                })
            }
            INPUT_MOUSE_BTN => {
                if buf.len() != 3 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::MouseBtn {
                    button: buf[1],
                    pressed: buf[2] != 0,
                })
            }
            INPUT_KEY_EVENT => {
                if buf.len() != 4 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::KeyEvent {
                    linux_keycode: u16::from_be_bytes([buf[1], buf[2]]),
                    pressed: buf[3] != 0,
                })
            }
            other => Err(MessageError::UnknownType(other)),
        }
    }
}

impl RemoteInputEvent {
    pub fn encode(&self) -> Result<BytesMut, MessageError> {
        let mut buf = BytesMut::new();
        match self {
            Self::Touch {
                action,
                pointer_id,
                buttons,
                x_norm,
                y_norm,
            } => {
                buf.reserve(8);
                buf.put_u8(REMOTE_TOUCH);
                buf.put_u8(*action);
                buf.put_u8(*pointer_id);
                buf.put_u8(*buttons);
                buf.put_u16(*x_norm);
                buf.put_u16(*y_norm);
            }
            Self::Scroll {
                x_norm,
                y_norm,
                h_scroll,
                v_scroll,
            } => {
                buf.reserve(9);
                buf.put_u8(REMOTE_SCROLL);
                buf.put_u16(*x_norm);
                buf.put_u16(*y_norm);
                buf.put_i16(*h_scroll);
                buf.put_i16(*v_scroll);
            }
            Self::Key {
                action,
                keycode,
                metastate,
                repeat,
            } => {
                buf.reserve(10);
                buf.put_u8(REMOTE_KEY);
                buf.put_u8(*action);
                buf.put_u16(*keycode);
                buf.put_u32(*metastate);
                buf.put_u16(*repeat);
            }
            Self::Text { text } => {
                let raw = text.as_bytes();
                if raw.len() > 1024 {
                    return Err(MessageError::InvalidLength);
                }
                buf.reserve(1 + raw.len());
                buf.put_u8(REMOTE_TEXT);
                buf.extend_from_slice(raw);
            }
            Self::Pointer {
                action,
                buttons,
                x_norm,
                y_norm,
                vscroll,
            } => {
                if *action > 3 {
                    return Err(MessageError::InvalidField);
                }
                buf.reserve(8);
                buf.put_u8(REMOTE_POINTER);
                buf.put_u8(*action);
                buf.put_u8(*buttons);
                buf.put_u16(*x_norm);
                buf.put_u16(*y_norm);
                buf.put_i8(*vscroll);
            }
        }
        Ok(buf)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        if buf.is_empty() {
            return Err(MessageError::InvalidLength);
        }
        match buf[0] {
            REMOTE_TOUCH => {
                if buf.len() != 8 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::Touch {
                    action: buf[1],
                    pointer_id: buf[2],
                    buttons: buf[3],
                    x_norm: u16::from_be_bytes([buf[4], buf[5]]),
                    y_norm: u16::from_be_bytes([buf[6], buf[7]]),
                })
            }
            REMOTE_SCROLL => {
                if buf.len() != 9 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::Scroll {
                    x_norm: u16::from_be_bytes([buf[1], buf[2]]),
                    y_norm: u16::from_be_bytes([buf[3], buf[4]]),
                    h_scroll: i16::from_be_bytes([buf[5], buf[6]]),
                    v_scroll: i16::from_be_bytes([buf[7], buf[8]]),
                })
            }
            REMOTE_KEY => {
                if buf.len() != 10 {
                    return Err(MessageError::InvalidLength);
                }
                Ok(Self::Key {
                    action: buf[1],
                    keycode: u16::from_be_bytes([buf[2], buf[3]]),
                    metastate: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                    repeat: u16::from_be_bytes([buf[8], buf[9]]),
                })
            }
            REMOTE_TEXT => {
                if buf.len() > 1025 {
                    return Err(MessageError::InvalidLength);
                }
                let text = std::str::from_utf8(&buf[1..])
                    .map_err(|_| MessageError::InvalidUtf8)?
                    .to_owned();
                Ok(Self::Text { text })
            }
            REMOTE_POINTER => {
                if buf.len() != 8 {
                    return Err(MessageError::InvalidLength);
                }
                let action = buf[1];
                if action > 3 {
                    return Err(MessageError::InvalidField);
                }
                Ok(Self::Pointer {
                    action,
                    buttons: buf[2],
                    x_norm: u16::from_be_bytes([buf[3], buf[4]]),
                    y_norm: u16::from_be_bytes([buf[5], buf[6]]),
                    vscroll: buf[7] as i8,
                })
            }
            other => Err(MessageError::UnknownType(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_control_messages_roundtrip() {
        let msgs = vec![
            ControlMessage::CreditGrant {
                target_channel: 0x02,
                credits_granted: 32,
                cumulative_bytes_consumed: 524_288,
            },
            ControlMessage::Heartbeat {
                is_pong: false,
                timestamp_ms: 123_456_789,
            },
            ControlMessage::Heartbeat {
                is_pong: true,
                timestamp_ms: 987_654_321,
            },
            ControlMessage::AuthChallenge { nonce: [0x11; 32] },
            ControlMessage::AuthResponse {
                pubkey: [0x22; 32],
                signature: [0x33; 64],
            },
            ControlMessage::AuthResult { ok: true },
            ControlMessage::AuthResult { ok: false },
            ControlMessage::AuthServerHello {
                server_nonce: [0x44; 32],
                server_ephemeral_pubkey: [0x04; 65],
            },
            ControlMessage::AuthClientFinish {
                client_nonce: [0x55; 32],
                client_ephemeral_pubkey: [0x04; 65],
                client_pubkey: [0x66; 32],
                client_signature: [0x77; 64],
            },
            ControlMessage::AuthServerFinish {
                accepted: Some(ServerAuthProof {
                    server_pubkey: [0x88; 32],
                    server_signature: [0x99; 64],
                    server_verify_mac: [0xAA; 32],
                }),
            },
            ControlMessage::AuthServerFinish { accepted: None },
            ControlMessage::StreamReq {
                max_fps: 120,
                bitrate_mbps: 25,
                codec: CODEC_H265,
            },
            ControlMessage::StreamAck {
                status: 0,
                width: 1920,
                height: 1080,
            },
            ControlMessage::StreamStop,
            ControlMessage::StreamStopped,
            ControlMessage::StreamKeyframeReq,
            ControlMessage::Ack {
                stream_id: 99,
                sequence_number: 42,
            },
            ControlMessage::DeviceStatus {
                battery_pct: 87,
                charging: true,
                tethering: false,
                hid_connected: true,
            },
        ];

        for msg in msgs {
            let encoded = msg.encode();
            let decoded = ControlMessage::decode(&encoded).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn exact_wire_bytes_for_control_messages() {
        let cg = ControlMessage::CreditGrant {
            target_channel: 0x02,
            credits_granted: 0x0020,
            cumulative_bytes_consumed: 0x0008_0000,
        }
        .encode();
        assert_eq!(&cg[..], &[0x01, 0x02, 0x00, 0x20, 0x00, 0x08, 0x00, 0x00]);

        let ping = ControlMessage::Heartbeat {
            is_pong: false,
            timestamp_ms: 0x0102_0304,
        }
        .encode();
        assert_eq!(&ping[..], &[0x02, 0x01, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04]);

        let ack = ControlMessage::Ack {
            stream_id: 0x0102,
            sequence_number: 0x0304_0506,
        }
        .encode();
        assert_eq!(&ack[..], &[0x20, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);

        let hello = ControlMessage::AuthServerHello {
            server_nonce: [0x11; 32],
            server_ephemeral_pubkey: [0x04; 65],
        }
        .encode();
        assert_eq!(hello.len(), 98);
        assert_eq!(hello[0], MSG_AUTH_SERVER_HELLO);
        assert_eq!(&hello[1..33], &[0x11; 32]);
        assert_eq!(&hello[33..98], &[0x04; 65]);

        let cfin = ControlMessage::AuthClientFinish {
            client_nonce: [0x22; 32],
            client_ephemeral_pubkey: [0x04; 65],
            client_pubkey: [0x33; 32],
            client_signature: [0x44; 64],
        }
        .encode();
        assert_eq!(cfin.len(), 194);
        assert_eq!(cfin[0], MSG_AUTH_CLIENT_FINISH);
        assert_eq!(&cfin[1..33], &[0x22; 32]);
        assert_eq!(&cfin[33..98], &[0x04; 65]);
        assert_eq!(&cfin[98..130], &[0x33; 32]);
        assert_eq!(&cfin[130..194], &[0x44; 64]);

        let sfin_rej = ControlMessage::AuthServerFinish { accepted: None }.encode();
        assert_eq!(&sfin_rej[..], &[MSG_AUTH_SERVER_FINISH, AUTH_REJECTED]);

        let sfin_ok = ControlMessage::AuthServerFinish {
            accepted: Some(ServerAuthProof {
                server_pubkey: [0x55; 32],
                server_signature: [0x66; 64],
                server_verify_mac: [0x77; 32],
            }),
        }
        .encode();
        assert_eq!(sfin_ok.len(), 130);
        assert_eq!(sfin_ok[0], MSG_AUTH_SERVER_FINISH);
        assert_eq!(sfin_ok[1], AUTH_OK);
        assert_eq!(&sfin_ok[2..34], &[0x55; 32]);
        assert_eq!(&sfin_ok[34..98], &[0x66; 64]);
        assert_eq!(&sfin_ok[98..130], &[0x77; 32]);

        let keyframe_req = ControlMessage::StreamKeyframeReq.encode();
        assert_eq!(&keyframe_req[..], &[MSG_STREAM_KEYFRAME_REQ]);
    }

    #[test]
    fn reject_invalid_control_messages() {
        assert_eq!(ControlMessage::decode(&[]), Err(MessageError::InvalidLength));
        assert_eq!(
            ControlMessage::decode(&[0x99]),
            Err(MessageError::UnknownType(0x99))
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_CREDIT_GRANT, 0x02, 0x00]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_HEARTBEAT, 0x03, 0, 0, 0, 0, 0, 1]),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_RESULT, 0x02]),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_HELLO; 97]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_HELLO; 99]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_CLIENT_FINISH; 193]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_CLIENT_FINISH; 195]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_FINISH]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_FINISH, 0x02]),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_FINISH, AUTH_REJECTED, 0x00]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_AUTH_SERVER_FINISH, AUTH_OK]),
            Err(MessageError::InvalidLength)
        );
        let mut sfin_short = vec![0u8; 129];
        sfin_short[0] = MSG_AUTH_SERVER_FINISH;
        sfin_short[1] = AUTH_OK;
        assert_eq!(
            ControlMessage::decode(&sfin_short),
            Err(MessageError::InvalidLength)
        );
        let mut sfin_long = vec![0u8; 131];
        sfin_long[0] = MSG_AUTH_SERVER_FINISH;
        sfin_long[1] = AUTH_OK;
        assert_eq!(
            ControlMessage::decode(&sfin_long),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            ControlMessage::decode(&[MSG_STREAM_KEYFRAME_REQ, 0x00]),
            Err(MessageError::InvalidLength)
        );
    }

    #[test]
    fn stream_start_meta_roundtrip_and_errors() {
        let meta = StreamStartMeta {
            total_len: 33_554_433,
            mime: "image/png".to_owned(),
            initial_data: BytesMut::from(&[0x89, 0x50, 0x4E, 0x47][..]),
        };
        let encoded = meta.encode().unwrap();
        assert_eq!(encoded.len(), 8 + 2 + 9 + 4);
        assert_eq!(&encoded[0..8], &33_554_433u64.to_be_bytes());
        assert_eq!(&encoded[8..10], &9u16.to_be_bytes());
        assert_eq!(&encoded[10..19], b"image/png");
        assert_eq!(&encoded[19..23], &[0x89, 0x50, 0x4E, 0x47]);

        let decoded = StreamStartMeta::decode(&encoded).unwrap();
        assert_eq!(decoded, meta);

        // Truncated header
        assert_eq!(
            StreamStartMeta::decode(&encoded[..9]),
            Err(MessageError::InvalidLength)
        );
        // Truncated mime
        assert_eq!(
            StreamStartMeta::decode(&encoded[..14]),
            Err(MessageError::InvalidLength)
        );
        // Invalid UTF-8 mime
        let mut bad_utf8 = encoded.clone();
        bad_utf8[10] = 0xFF;
        assert_eq!(
            StreamStartMeta::decode(&bad_utf8),
            Err(MessageError::InvalidUtf8)
        );
    }

    #[test]
    fn input_fallback_roundtrip_and_errors() {
        let events = [
            InputFallbackEvent::MouseRel {
                dx: -120,
                dy: 340,
                wheel: -1,
            },
            InputFallbackEvent::MouseBtn {
                button: 1,
                pressed: true,
            },
            InputFallbackEvent::KeyEvent {
                linux_keycode: 28,
                pressed: false,
            },
        ];

        for ev in events {
            let enc = ev.encode();
            assert_eq!(InputFallbackEvent::decode(&enc).unwrap(), ev);
        }

        assert_eq!(
            InputFallbackEvent::decode(&[INPUT_MOUSE_REL, 0, 1]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            InputFallbackEvent::decode(&[0x7F]),
            Err(MessageError::UnknownType(0x7F))
        );
    }

    #[test]
    fn remote_input_roundtrip_and_errors() {
        let events = [
            RemoteInputEvent::Touch {
                action: 0,
                pointer_id: 1,
                buttons: 1,
                x_norm: 32768,
                y_norm: 16384,
            },
            RemoteInputEvent::Scroll {
                x_norm: 1000,
                y_norm: 2000,
                h_scroll: -50,
                v_scroll: 100,
            },
            RemoteInputEvent::Key {
                action: 2,
                keycode: 4,
                metastate: 0,
                repeat: 0,
            },
            RemoteInputEvent::Text {
                text: "hola android".to_owned(),
            },
            RemoteInputEvent::Pointer {
                action: 0,
                buttons: 0,
                x_norm: 0x1234,
                y_norm: 0xABCD,
                vscroll: 0,
            },
            RemoteInputEvent::Pointer {
                action: 1,
                buttons: 1,
                x_norm: 100,
                y_norm: 200,
                vscroll: 0,
            },
            RemoteInputEvent::Pointer {
                action: 2,
                buttons: 0,
                x_norm: 100,
                y_norm: 200,
                vscroll: 0,
            },
            RemoteInputEvent::Pointer {
                action: 3,
                buttons: 2,
                x_norm: 65535,
                y_norm: 65535,
                vscroll: -12,
            },
        ];
        for ev in events {
            let enc = ev.encode().unwrap();
            assert_eq!(RemoteInputEvent::decode(&enc).unwrap(), ev);
        }

        let exact_ptr = RemoteInputEvent::Pointer {
            action: 3,
            buttons: 0x05,
            x_norm: 0x1234,
            y_norm: 0x5678,
            vscroll: -1,
        }
        .encode()
        .unwrap();
        assert_eq!(
            &exact_ptr[..],
            &[REMOTE_POINTER, 0x03, 0x05, 0x12, 0x34, 0x56, 0x78, 0xFF]
        );

        assert_eq!(
            RemoteInputEvent::Pointer {
                action: 4,
                buttons: 0,
                x_norm: 0,
                y_norm: 0,
                vscroll: 0,
            }
            .encode(),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            RemoteInputEvent::decode(&[REMOTE_POINTER, 4, 0, 0, 0, 0, 0, 0]),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            RemoteInputEvent::decode(&[REMOTE_POINTER, 0, 0, 0, 0, 0, 0]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            RemoteInputEvent::decode(&[REMOTE_POINTER, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            RemoteInputEvent::decode(&[REMOTE_TOUCH, 0]),
            Err(MessageError::InvalidLength)
        );
    }

    fn frame_file_drop_payload(json: &str, initial_data: &[u8]) -> BytesMut {
        let mut buf = BytesMut::new();
        buf.put_u16(json.len() as u16);
        buf.extend_from_slice(json.as_bytes());
        buf.extend_from_slice(initial_data);
        buf
    }

    #[test]
    fn file_drop_start_meta_roundtrip_and_escaping() {
        let meta = FileDropStartMeta {
            name: "my \"report\" \\ v1\n\t\x08\x0c\r\x1b — café 🚀.pdf".to_owned(),
            mime: "application/pdf".to_owned(),
            size: 123_456_789,
            initial_data: BytesMut::from(&b"%PDF-1.7"[..]),
        };
        let encoded = meta.encode_into().unwrap();
        let meta_len = u16::from_be_bytes([encoded[0], encoded[1]]) as usize;
        let json_part = std::str::from_utf8(&encoded[2..2 + meta_len]).unwrap();
        assert!(json_part.contains("\\\"report\\\""));
        assert!(json_part.contains("\\\\"));
        assert!(json_part.contains("\\n\\t\\b\\f\\r\\u001b"));
        assert_eq!(&encoded[2 + meta_len..], b"%PDF-1.7");

        let decoded = FileDropStartMeta::decode(&encoded).unwrap();
        assert_eq!(decoded, meta);

        // Empty mime defaults to application/octet-stream
        let empty_mime = FileDropStartMeta {
            name: "blob.bin".to_owned(),
            mime: String::new(),
            size: 0,
            initial_data: BytesMut::new(),
        };
        let enc_default = empty_mime.encode_into().unwrap();
        let dec_default = FileDropStartMeta::decode(&enc_default).unwrap();
        assert_eq!(dec_default.mime, "application/octet-stream");
        assert_eq!(dec_default.size, 0);
        assert!(dec_default.initial_data.is_empty());
    }

    #[test]
    fn file_drop_start_meta_parses_android_json_and_variants() {
        // Escaped forward slash from org.json.JSONObject, arbitrary key order, whitespace, unknown extra keys
        let android_json = concat!(
            " \n\t{ ",
            "\"extra_obj\" : { \"nested\" : [ 1, -2.5e+3, true, false, null, \"a\\/b\" ] } , ",
            "\"size\" : 9876543210 , ",
            "\"mime\" : \"application\\/pdf\" , ",
            "\"extra_flag\" : true , ",
            "\"name\" : \"invoice\\/2026\\u0020\\uD83D\\uDE80.pdf\" ",
            "} "
        );
        let payload = frame_file_drop_payload(android_json, b"hello-bytes");
        let parsed = FileDropStartMeta::decode(&payload).unwrap();
        assert_eq!(parsed.name, "invoice/2026 🚀.pdf");
        assert_eq!(parsed.mime, "application/pdf");
        assert_eq!(parsed.size, 9_876_543_210);
        assert_eq!(&parsed.initial_data[..], b"hello-bytes");

        // Omitted mime and null mime both default to application/octet-stream
        let no_mime = frame_file_drop_payload(r#"{"name":"a.dat","size":0}"#, b"");
        assert_eq!(
            FileDropStartMeta::decode(&no_mime).unwrap().mime,
            "application/octet-stream"
        );

        let null_mime = frame_file_drop_payload(r#"{"name":"a.dat","mime":null,"size":42}"#, b"x");
        let parsed_null_mime = FileDropStartMeta::decode(&null_mime).unwrap();
        assert_eq!(parsed_null_mime.mime, "application/octet-stream");
        assert_eq!(parsed_null_mime.size, 42);
        assert_eq!(&parsed_null_mime.initial_data[..], b"x");

        // Boundary: meta_len == 4096 succeeds
        let pad_len = 4096 - r#"{"name":"","size":1}"#.len();
        let big_name = "a".repeat(pad_len);
        let boundary_json = format!(r#"{{"name":"{big_name}","size":1}}"#);
        assert_eq!(boundary_json.len(), 4096);
        let boundary_payload = frame_file_drop_payload(&boundary_json, b"ok");
        let boundary_dec = FileDropStartMeta::decode(&boundary_payload).unwrap();
        assert_eq!(boundary_dec.name, big_name);
        assert_eq!(&boundary_dec.initial_data[..], b"ok");
    }

    #[test]
    fn file_drop_start_meta_rejects_malformed_oversized_and_truncated() {
        // Encode validations
        assert_eq!(
            FileDropStartMeta {
                name: String::new(),
                mime: "text/plain".to_owned(),
                size: 1,
                initial_data: BytesMut::new(),
            }
            .encode_into(),
            Err(MessageError::InvalidField)
        );
        assert_eq!(
            FileDropStartMeta {
                name: "x".repeat(4100),
                mime: "text/plain".to_owned(),
                size: 1,
                initial_data: BytesMut::new(),
            }
            .encode_into(),
            Err(MessageError::InvalidLength)
        );
        assert_eq!(
            FileDropStartMeta {
                name: "ok.bin".to_owned(),
                mime: "application/octet-stream".to_owned(),
                size: 20_000,
                initial_data: BytesMut::from(vec![0u8; crate::codec::MAX_PAYLOAD_SIZE].as_slice()),
            }
            .encode_into(),
            Err(MessageError::InvalidLength)
        );

        // Decode length / truncation errors
        assert_eq!(FileDropStartMeta::decode(&[]), Err(MessageError::InvalidLength));
        assert_eq!(
            FileDropStartMeta::decode(&[0x00]),
            Err(MessageError::InvalidLength)
        );
        // meta_len = 1 (< 2)
        assert_eq!(
            FileDropStartMeta::decode(&[0x00, 0x01, b'{']),
            Err(MessageError::InvalidLength)
        );
        // meta_len = 4097 (> 4096)
        let mut oversized = vec![0u8; 2 + 4097];
        oversized[0..2].copy_from_slice(&4097u16.to_be_bytes());
        assert_eq!(
            FileDropStartMeta::decode(&oversized),
            Err(MessageError::InvalidLength)
        );
        // Truncated buffer (< 2 + meta_len)
        assert_eq!(
            FileDropStartMeta::decode(&[0x00, 0x20, b'{', b'"']),
            Err(MessageError::InvalidLength)
        );

        // Invalid UTF-8 in JSON section
        let mut bad_utf8 = BytesMut::new();
        bad_utf8.put_u16(4);
        bad_utf8.extend_from_slice(&[0xFF, 0xFE, 0xFD, 0xFC]);
        assert_eq!(
            FileDropStartMeta::decode(&bad_utf8),
            Err(MessageError::InvalidUtf8)
        );

        // Malformed JSON and missing/invalid required fields
        let invalid_jsons = [
            r#"{}"#,
            r#"{"name":"","size":10}"#,
            r#"{"name":"a.txt"}"#,
            r#"{"size":10}"#,
            r#"{"name":"a.txt","size":-1}"#,
            r#"{"name":"a.txt","size":1.5}"#,
            r#"{"name":"a.txt","size":01}"#,
            r#"{"name":"a.txt","size":99999999999999999999999}"#,
            r#"{"name":"a.txt","size":1,}"#,
            r#"{"name":"a.txt","size":1} trailing"#,
            "{\"name\":\"a\nb\",\"size\":1}",
            r#"{"name":"a\uD800b","size":1}"#,
            r#"{"name":"a\uDC00b","size":1}"#,
            r#"{"name":"a\x20b","size":1}"#,
            r#"["not","an","object"]"#,
            r#"{"name":123,"size":1}"#,
        ];
        for bad in invalid_jsons {
            let payload = frame_file_drop_payload(bad, b"");
            assert_eq!(
                FileDropStartMeta::decode(&payload),
                Err(MessageError::InvalidField),
                "expected InvalidField for json: {bad}"
            );
        }
    }

    #[test]
    fn link_status_roundtrip() {
        for status in [
            LinkStatus::Idle,
            LinkStatus::Starting,
            LinkStatus::Active,
            LinkStatus::ErrUnknown,
            LinkStatus::ErrShizukuUnavailable,
            LinkStatus::ErrProvisioningFailed,
            LinkStatus::ErrWifiHardware,
            LinkStatus::ErrAssociationTimeout,
        ] {
            assert_eq!(LinkStatus::try_from(status.as_u8()).unwrap(), status);
        }
        assert_eq!(LinkStatus::try_from(0x42), Err(MessageError::InvalidField));
    }

    #[test]
    fn continuity_opcodes_match_spec_and_are_unique() {
        let android_to_linux = [
            (CONT_NOTIF_POSTED, 0x01),
            (CONT_NOTIF_REMOVED, 0x02),
            (CONT_NOTIF_SNAPSHOT, 0x03),
            (CONT_HANDOFF_FROM_PHONE, 0x04),
            (CONT_PHONE_MEDIA_STATE, 0x05),
            (CONT_FIND_PHONE_STATE, 0x06),
        ];
        let linux_to_android = [
            (CONT_NOTIF_DISMISS, 0x81),
            (CONT_NOTIF_REPLY, 0x82),
            (CONT_NOTIF_ACTION, 0x83),
            (CONT_HANDOFF_TO_PHONE, 0x84),
            (CONT_FIND_PHONE, 0x85),
            (CONT_PHONE_MEDIA_CONTROL, 0x86),
            (CONT_NOTIF_SYNC_REQ, 0x87),
        ];

        let mut seen = std::collections::HashSet::new();
        for (actual, expected) in android_to_linux.into_iter().chain(linux_to_android) {
            assert_eq!(actual, expected);
            assert!(seen.insert(actual), "duplicate continuity opcode 0x{actual:02x}");
        }
        assert_eq!(seen.len(), 13);
    }
}

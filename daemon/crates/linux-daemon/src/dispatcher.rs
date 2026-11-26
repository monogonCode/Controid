use crate::sender::PrioritySender;
use bytes::BytesMut;
use core_protocol::{
    CHANNEL_CLIP_DATA, CHANNEL_CLIP_META, CHANNEL_CONTINUITY, CHANNEL_CTRL, CHANNEL_DOCK,
    CHANNEL_FILE_DROP, CHANNEL_FILES, CHANNEL_INPUT_FALLBACK, CHANNEL_MEDIA_STREAM,
    ControlMessage, CryptoError, EphemeralKeyPair, FLAG_ABORT, FLAG_END, FLAG_START,
    FlowController, Frame, INITIAL_WINDOW_CREDITS, IdentityKeyPair, ProtocolCodec, SessionCipher,
    SessionKeys, client_auth_sign_payload, compute_transcript_c, compute_transcript_full,
    random_bytes_32, server_auth_sign_payload, validate_p256_public_key, verify_server_mac,
};
use futures::{SinkExt, StreamExt};
use futures::stream::SplitStream;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::codec::Framed;
use tracing::{debug, trace, warn};

pub const DEFAULT_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_TOMBSTONE_TTL: Duration = Duration::from_secs(8);
pub const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ChannelRouter {
    pub ctrl_tx: mpsc::Sender<Frame>,
    pub clip_meta_tx: mpsc::Sender<Frame>,
    pub clip_data_tx: mpsc::Sender<Frame>,
    pub media_tx: mpsc::Sender<Frame>,
    pub input_tx: mpsc::Sender<Frame>,
    pub files_tx: mpsc::Sender<Frame>,
    pub dock_tx: mpsc::Sender<Frame>,
    pub continuity_tx: mpsc::Sender<Frame>,
    pub file_drop_tx: mpsc::Sender<Frame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamState {
    pub channel_id: u8,
    pub expected_seq: u32,
    pub started_at: Instant,
    pub last_activity: Instant,
}

#[derive(Debug, Error)]
pub enum HandshakeError {
    #[error("l7 handshake timed out")]
    Timeout,
    #[error("tcp connection closed during l7 handshake")]
    UnexpectedEof,
    #[error("protocol framing error during handshake: {0}")]
    Io(#[from] io::Error),
    #[error("unexpected frame on channel 0x{0:02x} during handshake")]
    UnexpectedChannel(u8),
    #[error("invalid control message during handshake: {0}")]
    InvalidControlMessage(#[from] core_protocol::MessageError),
    #[error("unexpected control message during handshake")]
    UnexpectedControlMessage,
    #[error("peer rejected authentication")]
    Rejected,
    #[error("peer public key mismatch")]
    PeerKeyMismatch,
    #[error("peer requires legacy unencrypted handshake while encryption is required")]
    EncryptionRequired,
    #[error("handshake cryptography failed: {0}")]
    Crypto(String),
    #[error("peer server signature verification failed")]
    InvalidServerSignature,
}

impl From<CryptoError> for HandshakeError {
    fn from(err: CryptoError) -> Self {
        Self::Crypto(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeOutcome {
    pub verified_peer_pubkey: Option<[u8; 32]>,
    pub encrypted: bool,
}

#[derive(Debug, Error)]
pub enum DispatchError {
    #[error("fatal framing/protocol data error: {0}")]
    InvalidData(io::Error),
    #[error("transport i/o error: {0}")]
    Io(io::Error),
}

pub struct Dispatcher {
    router: ChannelRouter,
    sender: PrioritySender,
    active_streams: HashMap<(u8, u16), StreamState>,
    dead_streams: HashMap<(u8, u16), Instant>,
    inbound_clip_flow: FlowController,
    inbound_media_flow: FlowController,
    inbound_file_drop_flow: FlowController,
    outbound_clip_flow: FlowController,
    outbound_file_drop_flow: FlowController,
    media_needs_keyframe: Arc<AtomicBool>,
    last_keyframe_req: Option<Instant>,
    stream_timeout: Duration,
    tombstone_ttl: Duration,
    sweep_interval: Duration,
}

impl Dispatcher {
    pub fn new(router: ChannelRouter, sender: PrioritySender) -> Self {
        Self {
            router,
            sender,
            active_streams: HashMap::new(),
            dead_streams: HashMap::new(),
            inbound_clip_flow: FlowController::new(INITIAL_WINDOW_CREDITS),
            inbound_media_flow: FlowController::new(INITIAL_WINDOW_CREDITS),
            inbound_file_drop_flow: FlowController::new(INITIAL_WINDOW_CREDITS),
            outbound_clip_flow: FlowController::new(INITIAL_WINDOW_CREDITS),
            outbound_file_drop_flow: FlowController::new(INITIAL_WINDOW_CREDITS),
            media_needs_keyframe: Arc::new(AtomicBool::new(false)),
            last_keyframe_req: None,
            stream_timeout: DEFAULT_STREAM_TIMEOUT,
            tombstone_ttl: DEFAULT_TOMBSTONE_TTL,
            sweep_interval: DEFAULT_SWEEP_INTERVAL,
        }
    }

    pub fn with_outbound_clip_flow(mut self, outbound_clip_flow: FlowController) -> Self {
        self.outbound_clip_flow = outbound_clip_flow;
        self
    }

    pub fn with_outbound_file_drop_flow(
        mut self,
        outbound_file_drop_flow: FlowController,
    ) -> Self {
        self.outbound_file_drop_flow = outbound_file_drop_flow;
        self
    }

    pub fn with_media_keyframe_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.media_needs_keyframe = flag;
        self
    }

    pub fn with_timeouts(
        mut self,
        stream_timeout: Duration,
        tombstone_ttl: Duration,
        sweep_interval: Duration,
    ) -> Self {
        self.stream_timeout = stream_timeout;
        self.tombstone_ttl = tombstone_ttl;
        self.sweep_interval = sweep_interval;
        self
    }

    pub fn active_stream_count(&self) -> usize {
        self.active_streams.len()
    }

    pub fn is_tombstoned(&self, channel_id: u8, stream_id: u16, now: Instant) -> bool {
        self.dead_streams
            .get(&(channel_id, stream_id))
            .is_some_and(|expires_at| *expires_at > now)
    }

    pub async fn run<T>(
        mut self,
        mut stream: SplitStream<Framed<T, ProtocolCodec>>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), DispatchError>
    where
        T: AsyncRead + AsyncWrite + Unpin,
    {
        let mut ticker = tokio::time::interval(self.sweep_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Consume the immediate first tick so sweep runs after `sweep_interval`.
        ticker.tick().await;

        loop {
            tokio::select! {
                biased;

                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        self.abort_all_active_local();
                        return Ok(());
                    }
                }

                maybe_frame = stream.next() => {
                    match maybe_frame {
                        Some(Ok(frame)) => {
                            self.handle_frame(frame, Instant::now());
                        }
                        Some(Err(err)) if err.kind() == ErrorKind::InvalidData => {
                            warn!(error = %err, "fatal protocol frame error; closing TCP stream");
                            self.abort_all_active_local();
                            return Err(DispatchError::InvalidData(err));
                        }
                        Some(Err(err)) => {
                            self.abort_all_active_local();
                            return Err(DispatchError::Io(err));
                        }
                        None => {
                            self.abort_all_active_local();
                            return Ok(());
                        }
                    }
                }

                _ = ticker.tick() => {
                    self.sweep_stale_streams(Instant::now());
                }
            }
        }
    }

    pub fn handle_frame(&mut self, frame: Frame, now: Instant) {
        self.dead_streams.retain(|_, expires_at| *expires_at > now);

        match frame.channel_id {
            CHANNEL_CTRL => {
                self.handle_ctrl_frame(frame);
            }
            CHANNEL_INPUT_FALLBACK if frame.stream_id == 0 && (frame.flags & (FLAG_START | FLAG_ABORT)) == 0 => {
                let _ = self.dispatch_to_worker(frame, now);
            }
            CHANNEL_CLIP_META
            | CHANNEL_CLIP_DATA
            | CHANNEL_MEDIA_STREAM
            | CHANNEL_INPUT_FALLBACK
            | CHANNEL_FILES
            | CHANNEL_DOCK
            | CHANNEL_CONTINUITY
            | CHANNEL_FILE_DROP => {
                self.handle_stream_frame(frame, now);
            }
            other => {
                debug!(channel_id = other, stream_id = frame.stream_id, "dropping unknown channel frame");
            }
        }
    }

    fn handle_ctrl_frame(&self, frame: Frame) {
        match ControlMessage::decode(&frame.payload) {
            Ok(ControlMessage::CreditGrant {
                target_channel,
                credits_granted,
                cumulative_bytes_consumed,
            }) => {
                if target_channel == CHANNEL_CLIP_DATA {
                    self.outbound_clip_flow
                        .grant_credits(credits_granted, cumulative_bytes_consumed);
                } else if target_channel == CHANNEL_FILE_DROP {
                    self.outbound_file_drop_flow
                        .grant_credits(credits_granted, cumulative_bytes_consumed);
                }
            }
            Ok(ControlMessage::Heartbeat {
                is_pong: false,
                timestamp_ms,
            }) => {
                let pong = Frame::ctrl_urgent(
                    ControlMessage::Heartbeat {
                        is_pong: true,
                        timestamp_ms,
                    }
                    .encode(),
                );
                if let Err(err) = self.sender.try_send_high(pong) {
                    warn!(error = %err, "failed to enqueue heartbeat pong");
                }
            }
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "malformed control message payload");
                return;
            }
        }

        if let Err(err) = self.router.ctrl_tx.try_send(frame) {
            warn!(error = %err, "ctrl worker channel full/closed; dropping control frame");
        }
    }

    fn handle_stream_frame(&mut self, frame: Frame, now: Instant) {
        let channel_id = frame.channel_id;
        let stream_id = frame.stream_id;
        let key = (channel_id, stream_id);

        if stream_id == 0 {
            warn!(channel_id, "stream_id 0 reserved for CTRL; aborting");
            self.abort_stream(channel_id, stream_id, now, true);
            return;
        }

        if self.is_tombstoned(channel_id, stream_id, now) {
            trace!(channel_id, stream_id, "dropping frame for tombstoned stream");
            return;
        }

        if (frame.flags & FLAG_ABORT) != 0 {
            debug!(stream_id, channel_id, "received peer FLAG_ABORT");
            self.active_streams.remove(&key);
            self.dead_streams.insert(key, now + self.tombstone_ttl);
            let _ = self.dispatch_to_worker(
                Frame::new(channel_id, stream_id, FLAG_ABORT, 0, BytesMut::new()),
                now,
            );
            return;
        }

        if (frame.flags & FLAG_START) != 0 {
            if frame.sequence_number != 0 {
                warn!(
                    channel_id,
                    stream_id,
                    seq = frame.sequence_number,
                    "FLAG_START with non-zero sequence; aborting stream"
                );
                self.abort_stream(channel_id, stream_id, now, true);
                return;
            }
            if self.active_streams.contains_key(&key) {
                warn!(
                    channel_id,
                    stream_id,
                    "duplicate FLAG_START on active stream; aborting stream"
                );
                self.abort_stream(channel_id, stream_id, now, true);
                return;
            }

            let payload_len = frame.payload.len();
            let is_end = (frame.flags & FLAG_END) != 0;

            if !self.dispatch_to_worker(frame, now) {
                self.abort_stream(channel_id, stream_id, now, true);
                return;
            }

            self.reconcile_inbound_flow(channel_id, payload_len);

            if !is_end {
                self.active_streams.insert(
                    key,
                    StreamState {
                        channel_id,
                        expected_seq: 1,
                        started_at: now,
                        last_activity: now,
                    },
                );
            }
            return;
        }

        let Some(mut state) = self.active_streams.get(&key).copied() else {
            warn!(
                stream_id,
                channel_id,
                seq = frame.sequence_number,
                "continuation frame for unknown stream; aborting stream"
            );
            self.abort_stream(channel_id, stream_id, now, true);
            return;
        };

        if frame.sequence_number != state.expected_seq {
            warn!(
                stream_id,
                channel_id,
                expected_seq = state.expected_seq,
                got_seq = frame.sequence_number,
                "stream sequence mismatch; aborting only (channel_id, stream_id)"
            );
            self.abort_stream(channel_id, stream_id, now, true);
            return;
        }

        let Some(next_seq) = state.expected_seq.checked_add(1) else {
            warn!(channel_id, stream_id, "sequence overflow; aborting stream");
            self.abort_stream(channel_id, stream_id, now, true);
            return;
        };

        let payload_len = frame.payload.len();
        let is_end = (frame.flags & FLAG_END) != 0;

        if !self.dispatch_to_worker(frame, now) {
            self.abort_stream(channel_id, stream_id, now, true);
            return;
        }

        self.reconcile_inbound_flow(channel_id, payload_len);

        if is_end {
            self.active_streams.remove(&key);
        } else {
            state.expected_seq = next_seq;
            state.last_activity = now;
            self.active_streams.insert(key, state);
        }
    }

    pub fn sweep_stale_streams(&mut self, now: Instant) -> Vec<(u8, u16)> {
        self.dead_streams.retain(|_, expires_at| *expires_at > now);

        let expired: Vec<(u8, u16)> = self
            .active_streams
            .iter()
            .filter_map(|(&(channel_id, stream_id), state)| {
                let timeout = if channel_id == CHANNEL_MEDIA_STREAM {
                    self.stream_timeout.max(Duration::from_secs(60))
                } else {
                    self.stream_timeout
                };
                if now.duration_since(state.last_activity) >= timeout {
                    Some((channel_id, stream_id))
                } else {
                    None
                }
            })
            .collect();

        let mut aborted_keys = Vec::with_capacity(expired.len());
        for (channel_id, stream_id) in expired {
            warn!(stream_id, channel_id, "sweeping stale stream after timeout");
            self.abort_stream(channel_id, stream_id, now, true);
            aborted_keys.push((channel_id, stream_id));
        }
        aborted_keys
    }

    fn abort_all_active_local(&mut self) {
        let now = Instant::now();
        let active: Vec<(u8, u16)> = self.active_streams.drain().map(|(key, _)| key).collect();
        for (channel_id, stream_id) in active {
            let _ = self.dispatch_to_worker(
                Frame::new(channel_id, stream_id, FLAG_ABORT, 0, BytesMut::new()),
                now,
            );
        }
    }

    fn abort_stream(&mut self, channel_id: u8, stream_id: u16, now: Instant, notify_peer: bool) {
        let key = (channel_id, stream_id);
        self.active_streams.remove(&key);

        if stream_id != 0 {
            self.dead_streams.insert(key, now + self.tombstone_ttl);
        }

        let abort_frame = Frame::new(channel_id, stream_id, FLAG_ABORT, 0, BytesMut::new());
        if notify_peer
            && let Err(err) = self.sender.try_send_high(abort_frame.clone())
        {
            warn!(channel_id, stream_id, error = %err, "failed to enqueue FLAG_ABORT to peer");
        }
        let _ = self.dispatch_to_worker(abort_frame, now);
    }

    fn reconcile_inbound_flow(&self, channel_id: u8, payload_len: usize) {
        let flow = match channel_id {
            CHANNEL_CLIP_DATA => &self.inbound_clip_flow,
            CHANNEL_MEDIA_STREAM => &self.inbound_media_flow,
            CHANNEL_FILE_DROP => &self.inbound_file_drop_flow,
            _ => return,
        };

        if let Some((credits_granted, cumulative_bytes_consumed)) = flow.reconcile_bytes(payload_len) {
            let msg = ControlMessage::CreditGrant {
                target_channel: channel_id,
                credits_granted,
                cumulative_bytes_consumed,
            };
            if let Err(err) = self.sender.try_send_high(Frame::ctrl_urgent(msg.encode())) {
                warn!(channel_id, error = %err, "failed to enqueue CreditGrant");
            }
        }
    }

    fn dispatch_to_worker(&mut self, frame: Frame, now: Instant) -> bool {
        let tx = match frame.channel_id {
            CHANNEL_CTRL => &self.router.ctrl_tx,
            CHANNEL_CLIP_META => &self.router.clip_meta_tx,
            CHANNEL_CLIP_DATA => &self.router.clip_data_tx,
            CHANNEL_MEDIA_STREAM => &self.router.media_tx,
            CHANNEL_INPUT_FALLBACK => &self.router.input_tx,
            CHANNEL_FILES => &self.router.files_tx,
            CHANNEL_DOCK => &self.router.dock_tx,
            CHANNEL_CONTINUITY => &self.router.continuity_tx,
            CHANNEL_FILE_DROP => &self.router.file_drop_tx,
            _ => return false,
        };

        match tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(dropped)) => {
                if dropped.channel_id == CHANNEL_MEDIA_STREAM && (dropped.flags & FLAG_ABORT) == 0 {
                    self.media_needs_keyframe.store(true, Ordering::Release);
                    let should_req = match self.last_keyframe_req {
                        None => true,
                        Some(prev) => {
                            now.saturating_duration_since(prev) >= Duration::from_millis(500)
                        }
                    };
                    if should_req {
                        if let Err(err) = self.sender.try_send_high(Frame::ctrl_urgent(
                            ControlMessage::StreamKeyframeReq.encode(),
                        )) {
                            warn!(error = %err, "failed to enqueue StreamKeyframeReq");
                        }
                        self.last_keyframe_req = Some(now);
                    }
                    debug!(
                        stream_id = dropped.stream_id,
                        seq = dropped.sequence_number,
                        "media worker channel full; dropped frame and flagged keyframe recovery"
                    );
                    return true;
                }
                warn!(
                    channel_id = dropped.channel_id,
                    stream_id = dropped.stream_id,
                    "worker channel full; non-blocking drop/abort"
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(dropped)) => {
                debug!(
                    channel_id = dropped.channel_id,
                    stream_id = dropped.stream_id,
                    "worker channel closed"
                );
                false
            }
        }
    }
}

pub async fn perform_l7_handshake<T>(
    framed: &mut Framed<T, ProtocolCodec>,
    identity_key: &IdentityKeyPair,
    expected_peer_pubkey: Option<[u8; 32]>,
    require_encryption: bool,
) -> Result<HandshakeOutcome, HandshakeError>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let first_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.next())
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .ok_or(HandshakeError::UnexpectedEof)??;

    if first_frame.channel_id != CHANNEL_CTRL {
        return Err(HandshakeError::UnexpectedChannel(first_frame.channel_id));
    }

    match ControlMessage::decode(&first_frame.payload)? {
        ControlMessage::AuthServerHello {
            server_nonce,
            server_ephemeral_pubkey,
        } => {
            validate_p256_public_key(&server_ephemeral_pubkey)?;

            let client_nonce = random_bytes_32()?;
            let client_ephemeral = EphemeralKeyPair::generate()?;
            let client_ephemeral_pubkey = client_ephemeral.public_key_bytes();
            let transcript_c = compute_transcript_c(
                &server_nonce,
                &server_ephemeral_pubkey,
                &client_nonce,
                &client_ephemeral_pubkey,
            );
            let client_pubkey = identity_key.public_key_bytes();
            let client_signature = identity_key.sign(&client_auth_sign_payload(&transcript_c));

            let client_finish = ControlMessage::AuthClientFinish {
                client_nonce,
                client_ephemeral_pubkey,
                client_pubkey,
                client_signature,
            };
            tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                framed.send(Frame::ctrl_urgent(client_finish.encode())),
            )
            .await
            .map_err(|_| HandshakeError::Timeout)??;

            let finish_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.next())
                .await
                .map_err(|_| HandshakeError::Timeout)?
                .ok_or(HandshakeError::UnexpectedEof)??;

            if finish_frame.channel_id != CHANNEL_CTRL {
                return Err(HandshakeError::UnexpectedChannel(finish_frame.channel_id));
            }

            let proof = match ControlMessage::decode(&finish_frame.payload)? {
                ControlMessage::AuthServerFinish { accepted: None } => {
                    return Err(HandshakeError::Rejected);
                }
                ControlMessage::AuthServerFinish {
                    accepted: Some(proof),
                } => proof,
                _ => return Err(HandshakeError::UnexpectedControlMessage),
            };

            if let Some(expected) = expected_peer_pubkey
                && expected != proof.server_pubkey
            {
                return Err(HandshakeError::PeerKeyMismatch);
            }

            let transcript_full = compute_transcript_full(
                &server_nonce,
                &server_ephemeral_pubkey,
                &client_nonce,
                &client_ephemeral_pubkey,
                &client_pubkey,
                &proof.server_pubkey,
            );

            IdentityKeyPair::verify_ed25519(
                &proof.server_pubkey,
                &server_auth_sign_payload(&transcript_full),
                &proof.server_signature,
            )
            .map_err(|_| HandshakeError::InvalidServerSignature)?;

            let shared = client_ephemeral.agree(&server_ephemeral_pubkey)?;
            let keys = SessionKeys::derive(&shared, &transcript_full)?;
            verify_server_mac(&keys.server_verify_mac, &proof.server_verify_mac)?;

            framed
                .codec_mut()
                .enable_encryption(SessionCipher::from_client_keys(&keys));

            Ok(HandshakeOutcome {
                verified_peer_pubkey: Some(proof.server_pubkey),
                encrypted: true,
            })
        }
        ControlMessage::AuthChallenge { nonce } => {
            if require_encryption {
                return Err(HandshakeError::EncryptionRequired);
            }

            let signature = identity_key.sign(&nonce);
            let response = ControlMessage::AuthResponse {
                pubkey: identity_key.public_key_bytes(),
                signature,
            };
            tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                framed.send(Frame::ctrl_urgent(response.encode())),
            )
            .await
            .map_err(|_| HandshakeError::Timeout)??;

            let mut verified_peer = expected_peer_pubkey;

            loop {
                let next_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.next())
                    .await
                    .map_err(|_| HandshakeError::Timeout)?
                    .ok_or(HandshakeError::UnexpectedEof)??;

                if next_frame.channel_id != CHANNEL_CTRL {
                    return Err(HandshakeError::UnexpectedChannel(next_frame.channel_id));
                }

                match ControlMessage::decode(&next_frame.payload)? {
                    ControlMessage::AuthResponse {
                        pubkey,
                        signature: _,
                    } => {
                        if let Some(expected) = expected_peer_pubkey
                            && expected != pubkey
                        {
                            return Err(HandshakeError::PeerKeyMismatch);
                        }
                        verified_peer = Some(pubkey);
                    }
                    ControlMessage::AuthResult { ok: true } => {
                        return Ok(HandshakeOutcome {
                            verified_peer_pubkey: verified_peer,
                            encrypted: false,
                        });
                    }
                    ControlMessage::AuthResult { ok: false } => {
                        return Err(HandshakeError::Rejected);
                    }
                    _ => return Err(HandshakeError::UnexpectedControlMessage),
                }
            }
        }
        _ => Err(HandshakeError::UnexpectedControlMessage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BufMut;
    use core_protocol::{CREDIT_THRESHOLD_BYTES, MAX_PAYLOAD_SIZE, random_nonce_32};
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    #[allow(dead_code)]
    struct TestChannels {
        router: ChannelRouter,
        ctrl_rx: mpsc::Receiver<Frame>,
        clip_meta_rx: mpsc::Receiver<Frame>,
        clip_data_rx: mpsc::Receiver<Frame>,
        media_rx: mpsc::Receiver<Frame>,
        input_rx: mpsc::Receiver<Frame>,
        files_rx: mpsc::Receiver<Frame>,
        dock_rx: mpsc::Receiver<Frame>,
        continuity_rx: mpsc::Receiver<Frame>,
        file_drop_rx: mpsc::Receiver<Frame>,
    }

    fn make_channels(cap: usize) -> TestChannels {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(cap);
        let (clip_meta_tx, clip_meta_rx) = mpsc::channel(cap);
        let (clip_data_tx, clip_data_rx) = mpsc::channel(cap);
        let (media_tx, media_rx) = mpsc::channel(cap);
        let (input_tx, input_rx) = mpsc::channel(cap);
        let (files_tx, files_rx) = mpsc::channel(cap);
        let (dock_tx, dock_rx) = mpsc::channel(cap);
        let (continuity_tx, continuity_rx) = mpsc::channel(cap);
        let (file_drop_tx, file_drop_rx) = mpsc::channel(cap);
        TestChannels {
            router: ChannelRouter {
                ctrl_tx,
                clip_meta_tx,
                clip_data_tx,
                media_tx,
                input_tx,
                files_tx,
                dock_tx,
                continuity_tx,
                file_drop_tx,
            },
            ctrl_rx,
            clip_meta_rx,
            clip_data_rx,
            media_rx,
            input_rx,
            files_rx,
            dock_rx,
            continuity_rx,
            file_drop_rx,
        }
    }

    #[tokio::test]
    async fn sequence_mismatch_aborts_only_affected_stream_and_keeps_tcp_alive() {
        let mut ch = make_channels(16);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut peer = Framed::new(server, ProtocolCodec::new());
        let (_sink, stream) = Framed::new(client, ProtocolCodec::new()).split();

        let dispatcher = Dispatcher::new(ch.router, sender);
        let handle = tokio::spawn(dispatcher.run(stream, shutdown_rx));

        // Start stream 1 (valid) and stream 2 (valid)
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            1,
            FLAG_START,
            0,
            BytesMut::from(&b"s1-0"[..]),
        ))
        .await
        .unwrap();
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            2,
            FLAG_START,
            0,
            BytesMut::from(&b"s2-0"[..]),
        ))
        .await
        .unwrap();

        // Out-of-order seq on stream 1 (expected 1, send 5) -> abort ONLY stream 1
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            1,
            0,
            5,
            BytesMut::from(&b"s1-bad"[..]),
        ))
        .await
        .unwrap();

        // Subsequent chunk for dead/tombstoned stream 1 should be ignored
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            1,
            0,
            1,
            BytesMut::from(&b"s1-after-abort"[..]),
        ))
        .await
        .unwrap();

        // Stream 2 continues unaffected and finishes cleanly
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            2,
            FLAG_END,
            1,
            BytesMut::from(&b"s2-1"[..]),
        ))
        .await
        .unwrap();

        // Verify PrioritySender received FLAG_ABORT for stream 1
        let abort_out = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(abort_out.stream_id, 1);
        assert_eq!(abort_out.flags, FLAG_ABORT);

        // Verify worker received s1-0, s2-0, abort(1), s2-1 (no s1-bad or s1-after-abort)
        let f1 = ch.clip_data_rx.recv().await.unwrap();
        let f2 = ch.clip_data_rx.recv().await.unwrap();
        let f3 = ch.clip_data_rx.recv().await.unwrap();
        let f4 = ch.clip_data_rx.recv().await.unwrap();
        assert_eq!((f1.stream_id, f1.sequence_number), (1, 0));
        assert_eq!((f2.stream_id, f2.sequence_number), (2, 0));
        assert_eq!((f3.stream_id, f3.flags), (1, FLAG_ABORT));
        assert_eq!((f4.stream_id, f4.sequence_number, f4.flags), (2, 1, FLAG_END));

        let _ = shutdown_tx.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn invalid_magic_drops_tcp_with_invalid_data() {
        let ch = make_channels(16);
        let (sender, _high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let peer_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&[0xBA, 0x00, 0x00, 0x01]).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let (_sink, stream) = Framed::new(client, ProtocolCodec::new()).split();
        let dispatcher = Dispatcher::new(ch.router, sender);

        let res = dispatcher.run(stream, shutdown_rx).await;
        assert!(matches!(res, Err(DispatchError::InvalidData(_))));
        peer_task.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_payload_length_drops_tcp_with_invalid_data() {
        let ch = make_channels(16);
        let (sender, _high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let (client, mut server) = tokio::io::duplex(1024);
        let mut header = BytesMut::with_capacity(12);
        header.put_u8(core_protocol::MAGIC_BYTE);
        header.put_u8(CHANNEL_CLIP_DATA);
        header.put_u16(1);
        header.put_u16(FLAG_START);
        header.put_u16((MAX_PAYLOAD_SIZE + 1) as u16);
        header.put_u32(0);
        server.write_all(&header).await.unwrap();

        let (_sink, stream) = Framed::new(client, ProtocolCodec::new()).split();
        let dispatcher = Dispatcher::new(ch.router, sender);
        let res = dispatcher.run(stream, shutdown_rx).await;
        assert!(matches!(res, Err(DispatchError::InvalidData(_))));
    }

    #[tokio::test]
    async fn sweep_aborts_stale_streams_after_timeout_and_tombstones() {
        let mut ch = make_channels(16);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut peer = Framed::new(server, ProtocolCodec::new());
        let (_sink, stream) = Framed::new(client, ProtocolCodec::new()).split();

        let dispatcher = Dispatcher::new(ch.router, sender).with_timeouts(
            Duration::from_millis(60),
            Duration::from_secs(5),
            Duration::from_millis(15),
        );
        assert_eq!(DEFAULT_STREAM_TIMEOUT, Duration::from_secs(10));
        let handle = tokio::spawn(dispatcher.run(stream, shutdown_rx));

        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            77,
            FLAG_START,
            0,
            BytesMut::from(&b"stalled"[..]),
        ))
        .await
        .unwrap();

        // Receive initial frame in worker
        let first = ch.clip_data_rx.recv().await.unwrap();
        assert_eq!(first.stream_id, 77);

        let abort_out = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(abort_out.stream_id, 77);
        assert_eq!(abort_out.flags, FLAG_ABORT);

        let abort_worker = tokio::time::timeout(Duration::from_secs(1), ch.clip_data_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(abort_worker.stream_id, 77);
        assert_eq!(abort_worker.flags, FLAG_ABORT);

        // Sending late chunk within tombstone TTL should be ignored (no second abort)
        peer.send(Frame::new(
            CHANNEL_CLIP_DATA,
            77,
            0,
            1,
            BytesMut::from(&b"late"[..]),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(high_rx.try_recv().is_err());

        drop(peer);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn credit_grant_emitted_at_512kb_and_blocked_worker_never_freezes_reader() {
        // Blocked clip_meta channel capacity = 1 and never drained; ctrl_tx has capacity = 16
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(16);
        let (clip_meta_tx, _clip_meta_rx) = mpsc::channel(1); // intentionally un-drained!
        let (clip_data_tx, mut clip_data_rx) = mpsc::channel(32);
        let (media_tx, _media_rx) = mpsc::channel(16);
        let (input_tx, _input_rx) = mpsc::channel(16);
        let (files_tx, _files_rx) = mpsc::channel(16);
        let (dock_tx, _dock_rx) = mpsc::channel(16);
        let (continuity_tx, _continuity_rx) = mpsc::channel(16);
        let (file_drop_tx, _file_drop_rx) = mpsc::channel(16);

        let router = ChannelRouter {
            ctrl_tx,
            clip_meta_tx,
            clip_data_tx,
            media_tx,
            input_tx,
            files_tx,
            dock_tx,
            continuity_tx,
            file_drop_tx,
        };
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 16);
        let mut dispatcher = Dispatcher::new(router, sender);

        let now = Instant::now();
        // Saturate clip_meta_tx (capacity 1) and send another frame -> must not block
        dispatcher.handle_frame(
            Frame::new(CHANNEL_CLIP_META, 10, FLAG_START, 0, BytesMut::from(&b"m0"[..])),
            now,
        );
        dispatcher.handle_frame(
            Frame::new(CHANNEL_CLIP_META, 10, FLAG_END, 1, BytesMut::from(&b"m1"[..])),
            now,
        );
        // CTRL still gets processed immediately
        dispatcher.handle_frame(
            Frame::ctrl(ControlMessage::Heartbeat { is_pong: false, timestamp_ms: 42 }.encode()),
            now,
        );
        // Expect FLAG_ABORT for stalled clip_meta stream 10, followed by Heartbeat Pong
        let abort_frame = high_rx.try_recv().unwrap();
        assert_eq!(abort_frame.channel_id, CHANNEL_CLIP_META);
        assert_eq!(abort_frame.stream_id, 10);
        assert_eq!(abort_frame.flags, FLAG_ABORT);

        let pong_frame = high_rx.try_recv().unwrap();
        assert_eq!(
            ControlMessage::decode(&pong_frame.payload).unwrap(),
            ControlMessage::Heartbeat {
                is_pong: true,
                timestamp_ms: 42
            }
        );
        assert!(ctrl_rx.try_recv().is_ok());

        let chunk = vec![0xABu8; MAX_PAYLOAD_SIZE];
        for seq in 0..32u32 {
            let flags = if seq == 0 {
                FLAG_START
            } else if seq == 31 {
                FLAG_END
            } else {
                0
            };
            dispatcher.handle_frame(
                Frame::new(CHANNEL_CLIP_DATA, 55, flags, seq, chunk.as_slice()),
                now,
            );
            let _ = clip_data_rx.try_recv();
        }

        let grant_frame = high_rx.try_recv().unwrap();
        assert_eq!(grant_frame.channel_id, CHANNEL_CTRL);
        assert_eq!(
            ControlMessage::decode(&grant_frame.payload).unwrap(),
            ControlMessage::CreditGrant {
                target_channel: CHANNEL_CLIP_DATA,
                credits_granted: 32,
                cumulative_bytes_consumed: CREDIT_THRESHOLD_BYTES as u32,
            }
        );
    }

    #[tokio::test]
    async fn l7_handshake_signs_challenge_and_accepts_ok() {
        let (client_key, _) = IdentityKeyPair::generate().unwrap();
        let expected_pub = client_key.public_key_bytes();
        let nonce = random_nonce_32().unwrap();

        let (client_io, server_io) = tokio::io::duplex(4096);
        let mut client_framed = Framed::new(client_io, ProtocolCodec::new());
        let mut server_framed = Framed::new(server_io, ProtocolCodec::new());

        let server_task = tokio::spawn(async move {
            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthChallenge { nonce }.encode(),
                ))
                .await
                .unwrap();

            let resp_frame = server_framed.next().await.unwrap().unwrap();
            let ControlMessage::AuthResponse { pubkey, signature } =
                ControlMessage::decode(&resp_frame.payload).unwrap()
            else {
                panic!("expected AuthResponse");
            };
            assert_eq!(pubkey, expected_pub);
            IdentityKeyPair::verify_ed25519(&pubkey, &nonce, &signature).unwrap();

            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthResult { ok: true }.encode(),
                ))
                .await
                .unwrap();
        });

        let res = perform_l7_handshake(&mut client_framed, &client_key, None, false).await;
        assert_eq!(
            res.unwrap(),
            HandshakeOutcome {
                verified_peer_pubkey: None,
                encrypted: false,
            }
        );
        assert!(!client_framed.codec().is_encrypted());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn l7_handshake_returns_rejected_on_auth_failure() {
        let (client_key, _) = IdentityKeyPair::generate().unwrap();
        let nonce = random_nonce_32().unwrap();

        let (client_io, server_io) = tokio::io::duplex(4096);
        let mut client_framed = Framed::new(client_io, ProtocolCodec::new());
        let mut server_framed = Framed::new(server_io, ProtocolCodec::new());

        let server_task = tokio::spawn(async move {
            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthChallenge { nonce }.encode(),
                ))
                .await
                .unwrap();
            let _ = server_framed.next().await.unwrap().unwrap();
            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthResult { ok: false }.encode(),
                ))
                .await
                .unwrap();
        });

        let res = perform_l7_handshake(&mut client_framed, &client_key, None, false).await;
        assert!(matches!(res, Err(HandshakeError::Rejected)));
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn channel_files_routes_stream_frames_without_credit_grants() {
        let mut ch = make_channels(16);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let mut dispatcher = Dispatcher::new(ch.router, sender);

        let now = Instant::now();
        dispatcher.handle_frame(
            Frame::new(CHANNEL_FILES, 3, FLAG_START, 0, BytesMut::from(&b"part0"[..])),
            now,
        );
        dispatcher.handle_frame(
            Frame::new(CHANNEL_FILES, 3, FLAG_END, 1, BytesMut::from(&b"part1"[..])),
            now,
        );

        let f0 = ch.files_rx.recv().await.unwrap();
        let f1 = ch.files_rx.recv().await.unwrap();
        assert_eq!((f0.channel_id, f0.stream_id, f0.flags), (CHANNEL_FILES, 3, FLAG_START));
        assert_eq!((f1.channel_id, f1.stream_id, f1.flags), (CHANNEL_FILES, 3, FLAG_END));
        assert!(high_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn composite_stream_keys_isolate_channels_and_media_timeout_exempt() {
        let mut ch = make_channels(32);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 16);
        let mut dispatcher = Dispatcher::new(ch.router, sender).with_timeouts(
            Duration::from_secs(10),
            Duration::from_secs(8),
            Duration::from_secs(1),
        );

        let t0 = Instant::now();
        // Start sid=1 concurrently on CHANNEL_CLIP_DATA and CHANNEL_FILES
        dispatcher.handle_frame(
            Frame::new(CHANNEL_CLIP_DATA, 1, FLAG_START, 0, BytesMut::from(&b"clip0"[..])),
            t0,
        );
        dispatcher.handle_frame(
            Frame::new(CHANNEL_FILES, 1, FLAG_START, 0, BytesMut::from(&b"file0"[..])),
            t0,
        );
        // Start sid=0x8001 concurrently on CHANNEL_DOCK and CHANNEL_MEDIA_STREAM
        dispatcher.handle_frame(
            Frame::new(CHANNEL_DOCK, 0x8001, FLAG_START, 0, BytesMut::from(&b"dock0"[..])),
            t0,
        );
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 0x8001, FLAG_START, 0, BytesMut::from(&b"vid0"[..])),
            t0,
        );
        assert_eq!(dispatcher.active_stream_count(), 4);

        // Sequence mismatch on (CHANNEL_CLIP_DATA, 1) aborts ONLY CLIP_DATA sid=1
        dispatcher.handle_frame(
            Frame::new(CHANNEL_CLIP_DATA, 1, 0, 99, BytesMut::from(&b"bad"[..])),
            t0,
        );
        assert!(dispatcher.is_tombstoned(CHANNEL_CLIP_DATA, 1, t0));
        assert!(!dispatcher.is_tombstoned(CHANNEL_FILES, 1, t0));
        let abort_clip = high_rx.try_recv().unwrap();
        assert_eq!((abort_clip.channel_id, abort_clip.stream_id, abort_clip.flags), (CHANNEL_CLIP_DATA, 1, FLAG_ABORT));

        // (CHANNEL_FILES, 1) continues cleanly to completion
        dispatcher.handle_frame(
            Frame::new(CHANNEL_FILES, 1, FLAG_END, 1, BytesMut::from(&b"file1"[..])),
            t0,
        );
        let f0 = ch.files_rx.try_recv().unwrap();
        let f1 = ch.files_rx.try_recv().unwrap();
        assert_eq!((f0.stream_id, f0.sequence_number), (1, 0));
        assert_eq!((f1.stream_id, f1.sequence_number, f1.flags), (1, 1, FLAG_END));

        // Peer FLAG_ABORT on (CHANNEL_DOCK, 0x8001) tombstones ONLY DOCK 0x8001
        dispatcher.handle_frame(
            Frame::new(CHANNEL_DOCK, 0x8001, FLAG_ABORT, 0, BytesMut::new()),
            t0,
        );
        assert!(dispatcher.is_tombstoned(CHANNEL_DOCK, 0x8001, t0));
        assert!(!dispatcher.is_tombstoned(CHANNEL_MEDIA_STREAM, 0x8001, t0));
        assert_eq!(dispatcher.active_stream_count(), 1);

        // (CHANNEL_MEDIA_STREAM, 0x8001) continues unaffected
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 0x8001, 0, 1, BytesMut::from(&b"vid1"[..])),
            t0 + Duration::from_secs(1),
        );
        let m0 = ch.media_rx.try_recv().unwrap();
        let m1 = ch.media_rx.try_recv().unwrap();
        assert_eq!((m0.stream_id, m0.sequence_number), (0x8001, 0));
        assert_eq!((m1.stream_id, m1.sequence_number), (0x8001, 1));

        // Sweep test: start a short-timeout clip stream at t0 + 1s alongside active media stream
        let t1 = t0 + Duration::from_secs(1);
        dispatcher.handle_frame(
            Frame::new(CHANNEL_CLIP_DATA, 9, FLAG_START, 0, BytesMut::from(&b"c9"[..])),
            t1,
        );
        assert_eq!(dispatcher.active_stream_count(), 2);

        // At t1 + 15s (>= 10s clip timeout, < 60s media timeout), only CLIP_DATA sid=9 sweeps
        let swept_15s = dispatcher.sweep_stale_streams(t1 + Duration::from_secs(15));
        assert_eq!(swept_15s, vec![(CHANNEL_CLIP_DATA, 9)]);
        assert_eq!(dispatcher.active_stream_count(), 1);
        assert!(!dispatcher.is_tombstoned(CHANNEL_MEDIA_STREAM, 0x8001, t1 + Duration::from_secs(15)));

        // At t1 + 60s, CHANNEL_MEDIA_STREAM is also swept
        let swept_60s = dispatcher.sweep_stale_streams(t1 + Duration::from_secs(60));
        assert_eq!(swept_60s, vec![(CHANNEL_MEDIA_STREAM, 0x8001)]);
        assert_eq!(dispatcher.active_stream_count(), 0);
    }

    #[tokio::test]
    async fn media_backpressure_keeps_stream_alive_and_throttles_keyframe_requests() {
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(16);
        let (clip_meta_tx, _clip_meta_rx) = mpsc::channel(16);
        let (clip_data_tx, _clip_data_rx) = mpsc::channel(16);
        let (media_tx, mut media_rx) = mpsc::channel(1);
        let (input_tx, _input_rx) = mpsc::channel(16);
        let (files_tx, _files_rx) = mpsc::channel(16);
        let (dock_tx, _dock_rx) = mpsc::channel(16);
        let (continuity_tx, _continuity_rx) = mpsc::channel(16);
        let (file_drop_tx, _file_drop_rx) = mpsc::channel(16);

        let router = ChannelRouter {
            ctrl_tx,
            clip_meta_tx,
            clip_data_tx,
            media_tx,
            input_tx,
            files_tx,
            dock_tx,
            continuity_tx,
            file_drop_tx,
        };
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 16);
        let keyframe_flag = Arc::new(AtomicBool::new(false));
        let mut dispatcher =
            Dispatcher::new(router, sender).with_media_keyframe_flag(Arc::clone(&keyframe_flag));

        let t0 = Instant::now();
        let chunk = vec![0x5Au8; MAX_PAYLOAD_SIZE];

        // seq=0 fills media_tx (capacity 1)
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 1, FLAG_START, 0, chunk.as_slice()),
            t0,
        );
        assert!(!keyframe_flag.load(Ordering::Acquire));
        assert!(high_rx.try_recv().is_err());

        // seq=1 hits media_tx Full -> sets flag, requests keyframe, keeps stream alive
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 1, 0, 1, chunk.as_slice()),
            t0,
        );
        assert!(keyframe_flag.load(Ordering::Acquire));
        assert_eq!(dispatcher.active_stream_count(), 1);
        assert!(!dispatcher.is_tombstoned(CHANNEL_MEDIA_STREAM, 1, t0));
        let kf1 = high_rx.try_recv().unwrap();
        assert_eq!(
            ControlMessage::decode(&kf1.payload).unwrap(),
            ControlMessage::StreamKeyframeReq
        );

        // seq=2 at +200ms is throttled (< 500ms), no second StreamKeyframeReq
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 1, 0, 2, chunk.as_slice()),
            t0 + Duration::from_millis(200),
        );
        assert!(high_rx.try_recv().is_err());

        // seq=3 at +500ms triggers another StreamKeyframeReq
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 1, 0, 3, chunk.as_slice()),
            t0 + Duration::from_millis(500),
        );
        let kf2 = high_rx.try_recv().unwrap();
        assert_eq!(
            ControlMessage::decode(&kf2.payload).unwrap(),
            ControlMessage::StreamKeyframeReq
        );

        // Continue through seq=31 (32 * 16 KiB = 512 KiB) -> CreditGrant must still fire!
        for seq in 4..32u32 {
            dispatcher.handle_frame(
                Frame::new(CHANNEL_MEDIA_STREAM, 1, 0, seq, chunk.as_slice()),
                t0 + Duration::from_millis(550),
            );
        }
        let grant = high_rx.try_recv().unwrap();
        assert_eq!(
            ControlMessage::decode(&grant.payload).unwrap(),
            ControlMessage::CreditGrant {
                target_channel: CHANNEL_MEDIA_STREAM,
                credits_granted: 32,
                cumulative_bytes_consumed: CREDIT_THRESHOLD_BYTES as u32,
            }
        );

        // Drain the buffered seq=0 frame, then send seq=32 with FLAG_END -> delivered in order
        let drained = media_rx.try_recv().unwrap();
        assert_eq!(drained.sequence_number, 0);
        dispatcher.handle_frame(
            Frame::new(CHANNEL_MEDIA_STREAM, 1, FLAG_END, 32, BytesMut::from(&b"idr-tail"[..])),
            t0 + Duration::from_millis(600),
        );
        let final_frame = media_rx.try_recv().unwrap();
        assert_eq!(final_frame.sequence_number, 32);
        assert_eq!(final_frame.flags, FLAG_END);
        assert_eq!(dispatcher.active_stream_count(), 0);
    }

    async fn run_mock_v2_server(
        mut server_framed: Framed<tokio::io::DuplexStream, ProtocolCodec>,
        server_key: IdentityKeyPair,
        expected_client_pub: [u8; 32],
        accept: bool,
        tamper_sig: bool,
        tamper_mac: bool,
    ) -> Option<Framed<tokio::io::DuplexStream, ProtocolCodec>> {
        let server_nonce = random_bytes_32().unwrap();
        let server_eph = EphemeralKeyPair::generate().unwrap();
        let server_eph_pub = server_eph.public_key_bytes();

        server_framed
            .send(Frame::ctrl_urgent(
                ControlMessage::AuthServerHello {
                    server_nonce,
                    server_ephemeral_pubkey: server_eph_pub,
                }
                .encode(),
            ))
            .await
            .unwrap();

        let finish_frame = server_framed.next().await.unwrap().unwrap();
        let ControlMessage::AuthClientFinish {
            client_nonce,
            client_ephemeral_pubkey,
            client_pubkey,
            client_signature,
        } = ControlMessage::decode(&finish_frame.payload).unwrap()
        else {
            panic!("expected AuthClientFinish");
        };

        assert_eq!(client_pubkey, expected_client_pub);
        let tc = compute_transcript_c(
            &server_nonce,
            &server_eph_pub,
            &client_nonce,
            &client_ephemeral_pubkey,
        );
        IdentityKeyPair::verify_ed25519(
            &client_pubkey,
            &client_auth_sign_payload(&tc),
            &client_signature,
        )
        .unwrap();

        if !accept {
            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthServerFinish { accepted: None }.encode(),
                ))
                .await
                .unwrap();
            return None;
        }

        let server_pubkey = server_key.public_key_bytes();
        let tf = compute_transcript_full(
            &server_nonce,
            &server_eph_pub,
            &client_nonce,
            &client_ephemeral_pubkey,
            &client_pubkey,
            &server_pubkey,
        );
        let mut server_signature = server_key.sign(&server_auth_sign_payload(&tf));
        if tamper_sig {
            server_signature[0] ^= 0xFF;
        }
        let shared = server_eph.agree(&client_ephemeral_pubkey).unwrap();
        let keys = SessionKeys::derive(&shared, &tf).unwrap();
        let mut server_verify_mac = keys.server_verify_mac;
        if tamper_mac {
            server_verify_mac[0] ^= 0xFF;
        }

        server_framed
            .send(Frame::ctrl_urgent(
                ControlMessage::AuthServerFinish {
                    accepted: Some(core_protocol::ServerAuthProof {
                        server_pubkey,
                        server_signature,
                        server_verify_mac,
                    }),
                }
                .encode(),
            ))
            .await
            .unwrap();

        server_framed
            .codec_mut()
            .enable_encryption(SessionCipher::from_server_keys(&keys));
        Some(server_framed)
    }

    #[tokio::test]
    async fn v2_handshake_mutual_auth_enables_encryption_and_exchanges_frames() {
        let (client_key, _) = IdentityKeyPair::generate().unwrap();
        let (server_key, _) = IdentityKeyPair::generate().unwrap();
        let client_pub = client_key.public_key_bytes();
        let server_pub = server_key.public_key_bytes();

        let (client_io, server_io) = tokio::io::duplex(8192);
        let mut client_framed = Framed::new(client_io, ProtocolCodec::new());
        let server_framed = Framed::new(server_io, ProtocolCodec::new());

        let server_task = tokio::spawn(run_mock_v2_server(
            server_framed,
            server_key,
            client_pub,
            true,
            false,
            false,
        ));

        let outcome = perform_l7_handshake(&mut client_framed, &client_key, None, true)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            HandshakeOutcome {
                verified_peer_pubkey: Some(server_pub),
                encrypted: true,
            }
        );
        assert!(client_framed.codec().is_encrypted());

        let mut server_framed = server_task.await.unwrap().unwrap();
        assert!(server_framed.codec().is_encrypted());

        let c2s = Frame::new(
            CHANNEL_DOCK,
            0x8001,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(&b"hello-encrypted-server"[..]),
        );
        client_framed.send(c2s.clone()).await.unwrap();
        assert_eq!(server_framed.next().await.unwrap().unwrap(), c2s);

        let s2c = Frame::new(
            CHANNEL_MEDIA_STREAM,
            1,
            FLAG_START,
            0,
            BytesMut::from(&b"hello-encrypted-client"[..]),
        );
        server_framed.send(s2c.clone()).await.unwrap();
        assert_eq!(client_framed.next().await.unwrap().unwrap(), s2c);
    }

    #[tokio::test]
    async fn v2_handshake_rejects_wrong_expected_peer_pubkey_tampered_sig_and_denied() {
        // Case 1: wrong expected_peer_pubkey -> PeerKeyMismatch
        let (client_key, _) = IdentityKeyPair::generate().unwrap();
        let (server_key, _) = IdentityKeyPair::generate().unwrap();
        let client_pub = client_key.public_key_bytes();

        let (client_io, server_io) = tokio::io::duplex(8192);
        let mut client_framed = Framed::new(client_io, ProtocolCodec::new());
        let server_framed = Framed::new(server_io, ProtocolCodec::new());
        let srv = tokio::spawn(run_mock_v2_server(
            server_framed,
            server_key,
            client_pub,
            true,
            false,
            false,
        ));
        let err = perform_l7_handshake(&mut client_framed, &client_key, Some([0xFF; 32]), true)
            .await
            .unwrap_err();
        assert!(matches!(err, HandshakeError::PeerKeyMismatch));
        let _ = srv.await.unwrap();

        // Case 2: tampered server signature -> InvalidServerSignature
        let (server_key2, _) = IdentityKeyPair::generate().unwrap();
        let server_pub2 = server_key2.public_key_bytes();
        let (client_io2, server_io2) = tokio::io::duplex(8192);
        let mut client_framed2 = Framed::new(client_io2, ProtocolCodec::new());
        let server_framed2 = Framed::new(server_io2, ProtocolCodec::new());
        let srv2 = tokio::spawn(run_mock_v2_server(
            server_framed2,
            server_key2,
            client_pub,
            true,
            true,
            false,
        ));
        let err2 =
            perform_l7_handshake(&mut client_framed2, &client_key, Some(server_pub2), true)
                .await
                .unwrap_err();
        assert!(matches!(err2, HandshakeError::InvalidServerSignature));
        let _ = srv2.await.unwrap();

        // Case 3: tampered server_verify_mac -> Crypto
        let (server_key3, _) = IdentityKeyPair::generate().unwrap();
        let server_pub3 = server_key3.public_key_bytes();
        let (client_io3, server_io3) = tokio::io::duplex(8192);
        let mut client_framed3 = Framed::new(client_io3, ProtocolCodec::new());
        let server_framed3 = Framed::new(server_io3, ProtocolCodec::new());
        let srv3 = tokio::spawn(run_mock_v2_server(
            server_framed3,
            server_key3,
            client_pub,
            true,
            false,
            true,
        ));
        let err3 =
            perform_l7_handshake(&mut client_framed3, &client_key, Some(server_pub3), true)
                .await
                .unwrap_err();
        assert!(matches!(err3, HandshakeError::Crypto(_)));
        let _ = srv3.await.unwrap();

        // Case 4: server denies auth -> Rejected
        let (server_key4, _) = IdentityKeyPair::generate().unwrap();
        let (client_io4, server_io4) = tokio::io::duplex(8192);
        let mut client_framed4 = Framed::new(client_io4, ProtocolCodec::new());
        let server_framed4 = Framed::new(server_io4, ProtocolCodec::new());
        let srv4 = tokio::spawn(run_mock_v2_server(
            server_framed4,
            server_key4,
            client_pub,
            false,
            false,
            false,
        ));
        let err4 = perform_l7_handshake(&mut client_framed4, &client_key, None, true)
            .await
            .unwrap_err();
        assert!(matches!(err4, HandshakeError::Rejected));
        let _ = srv4.await.unwrap();
    }

    #[tokio::test]
    async fn l7_handshake_rejects_v1_peer_when_encryption_required() {
        let (client_key, _) = IdentityKeyPair::generate().unwrap();
        let nonce = random_nonce_32().unwrap();

        let (client_io, server_io) = tokio::io::duplex(4096);
        let mut client_framed = Framed::new(client_io, ProtocolCodec::new());
        let mut server_framed = Framed::new(server_io, ProtocolCodec::new());

        let server_task = tokio::spawn(async move {
            server_framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthChallenge { nonce }.encode(),
                ))
                .await
                .unwrap();
        });

        let err = perform_l7_handshake(&mut client_framed, &client_key, None, true)
            .await
            .unwrap_err();
        assert!(matches!(err, HandshakeError::EncryptionRequired));
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn channel_continuity_routes_and_isolates_composite_streams() {
        let mut ch = make_channels(16);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(16, 16);
        let mut dispatcher = Dispatcher::new(ch.router, sender);

        let now = Instant::now();
        // Start sid=0x4001 on both CHANNEL_CONTINUITY and CHANNEL_DOCK concurrently
        dispatcher.handle_frame(
            Frame::new(
                CHANNEL_CONTINUITY,
                0x4001,
                FLAG_START,
                0,
                BytesMut::from(&b"cont-part0"[..]),
            ),
            now,
        );
        dispatcher.handle_frame(
            Frame::new(
                CHANNEL_DOCK,
                0x4001,
                FLAG_START,
                0,
                BytesMut::from(&b"dock-part0"[..]),
            ),
            now,
        );
        assert_eq!(dispatcher.active_stream_count(), 2);

        // Sequence mismatch on CHANNEL_DOCK sid=0x4001 aborts ONLY DOCK, leaving CONTINUITY intact
        dispatcher.handle_frame(
            Frame::new(
                CHANNEL_DOCK,
                0x4001,
                0,
                99,
                BytesMut::from(&b"dock-bad"[..]),
            ),
            now,
        );
        assert!(dispatcher.is_tombstoned(CHANNEL_DOCK, 0x4001, now));
        assert!(!dispatcher.is_tombstoned(CHANNEL_CONTINUITY, 0x4001, now));
        let dock_abort = high_rx.try_recv().unwrap();
        assert_eq!(
            (dock_abort.channel_id, dock_abort.stream_id, dock_abort.flags),
            (CHANNEL_DOCK, 0x4001, FLAG_ABORT)
        );

        // CHANNEL_CONTINUITY sid=0x4001 completes cleanly without credit grants
        dispatcher.handle_frame(
            Frame::new(
                CHANNEL_CONTINUITY,
                0x4001,
                FLAG_END,
                1,
                BytesMut::from(&b"cont-part1"[..]),
            ),
            now,
        );
        let c0 = ch.continuity_rx.recv().await.unwrap();
        let c1 = ch.continuity_rx.recv().await.unwrap();
        assert_eq!(
            (c0.channel_id, c0.stream_id, c0.flags, c0.sequence_number),
            (CHANNEL_CONTINUITY, 0x4001, FLAG_START, 0)
        );
        assert_eq!(
            (c1.channel_id, c1.stream_id, c1.flags, c1.sequence_number),
            (CHANNEL_CONTINUITY, 0x4001, FLAG_END, 1)
        );
        assert_eq!(dispatcher.active_stream_count(), 0);
        assert!(high_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn channel_file_drop_routes_emits_512kb_credit_grant_and_wakes_outbound_flow() {
        let mut ch = make_channels(64);
        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(64, 16);
        let outbound_flow = FlowController::new(1);
        assert!(outbound_flow.try_acquire_credit());
        assert_eq!(outbound_flow.available_credits(), 0);

        let mut dispatcher =
            Dispatcher::new(ch.router, sender).with_outbound_file_drop_flow(outbound_flow.clone());
        let now = Instant::now();

        let chunk = vec![0xCDu8; MAX_PAYLOAD_SIZE];
        for seq in 0..32u32 {
            let flags = if seq == 0 {
                FLAG_START
            } else if seq == 31 {
                FLAG_END
            } else {
                0
            };
            dispatcher.handle_frame(
                Frame::new(CHANNEL_FILE_DROP, 0x1001, flags, seq, chunk.as_slice()),
                now,
            );
            let routed = ch.file_drop_rx.try_recv().unwrap();
            assert_eq!(routed.channel_id, CHANNEL_FILE_DROP);
            assert_eq!(routed.stream_id, 0x1001);
            assert_eq!(routed.sequence_number, seq);
        }
        assert_eq!(dispatcher.active_stream_count(), 0);

        let grant_frame = high_rx.try_recv().unwrap();
        assert_eq!(grant_frame.channel_id, CHANNEL_CTRL);
        assert_eq!(
            ControlMessage::decode(&grant_frame.payload).unwrap(),
            ControlMessage::CreditGrant {
                target_channel: CHANNEL_FILE_DROP,
                credits_granted: 32,
                cumulative_bytes_consumed: CREDIT_THRESHOLD_BYTES as u32,
            }
        );

        let waiter = outbound_flow.clone();
        let wait_task = tokio::spawn(async move { waiter.acquire_credit().await });
        tokio::task::yield_now().await;
        assert!(!wait_task.is_finished());

        let inbound_grant = Frame::ctrl_urgent(
            ControlMessage::CreditGrant {
                target_channel: CHANNEL_FILE_DROP,
                credits_granted: 4,
                cumulative_bytes_consumed: 65_536,
            }
            .encode(),
        );
        dispatcher.handle_frame(inbound_grant, now);

        assert!(
            tokio::time::timeout(Duration::from_secs(1), wait_task)
                .await
                .unwrap()
                .unwrap()
        );
        assert_eq!(outbound_flow.available_credits(), 3);
        assert_eq!(outbound_flow.cumulative_bytes(), 65_536);
    }
}

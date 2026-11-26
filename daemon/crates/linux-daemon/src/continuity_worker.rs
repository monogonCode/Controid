use crate::config::ContinuityConfig;
use crate::ipc::IpcEvent;
use crate::notify;
use crate::sender::{OutgoingPriority, PrioritySender};
use crate::state::CommandError;
use bytes::{BufMut, BytesMut};
use core_protocol::{
    CHANNEL_CONTINUITY, CONT_FIND_PHONE, CONT_FIND_PHONE_STATE, CONT_HANDOFF_FROM_PHONE,
    CONT_HANDOFF_TO_PHONE, CONT_NOTIF_ACTION, CONT_NOTIF_DISMISS, CONT_NOTIF_POSTED,
    CONT_NOTIF_REMOVED, CONT_NOTIF_REPLY, CONT_NOTIF_SNAPSHOT, CONT_NOTIF_SYNC_REQ,
    CONT_PHONE_MEDIA_CONTROL, CONT_PHONE_MEDIA_STATE, EchoSuppressor, FLAG_ABORT, FLAG_END,
    FLAG_START, FLAG_URGENT, Frame, MAX_PAYLOAD_SIZE, compute_clipboard_echo_hash,
};
use futures::StreamExt;
use hyprland_client::{ClipboardPayload, CompositorBackend};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use tokio::process::Command as TokioCommand;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use zbus::message::Type as MessageType;
use zbus::{MatchRule, MessageStream};

pub const CONTINUITY_STREAM_ID_MIN: u16 = 0x4001;
pub const CONTINUITY_STREAM_ID_MAX: u16 = 0x7FFE;
pub const MAX_CONTINUITY_MSG_BYTES: usize = 256 * 1024;
const CONTINUITY_TX_CHANNEL_CAP: usize = 64;
const CONTINUITY_CMD_CHANNEL_CAP: usize = 64;
const MAX_DESKTOP_NOTIFICATION_ACTIONS: usize = 3;
const FIND_PHONE_DEFAULT_DURATION_SECS: u16 = 15;
const FIND_PHONE_MIN_DURATION_SECS: u16 = 3;
const FIND_PHONE_MAX_DURATION_SECS: u16 = 60;
const NOTIFY_DBUS_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_DBUS_IFACE: &str = "org.freedesktop.Notifications";

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirroredNotification {
    pub key: String,
    #[serde(rename = "package")]
    pub package: String,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub sub_text: Option<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
    #[serde(default = "default_true")]
    pub clearable: bool,
    #[serde(default)]
    pub can_reply: bool,
    #[serde(default)]
    pub reply_label: Option<String>,
    #[serde(default)]
    pub actions: Vec<NotificationAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneMediaState {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub app: String,
    pub volume_pct: u8,
    pub muted: bool,
}

#[derive(Debug, Deserialize)]
struct KeyOnlyPayload {
    key: String,
}

#[derive(Debug, Deserialize)]
struct SnapshotPayload {
    #[serde(default)]
    notifications: Vec<MirroredNotification>,
}

#[derive(Debug, Deserialize)]
struct HandoffPayload {
    url: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FindPhoneStatePayload {
    active: bool,
}

#[derive(Debug)]
enum ContinuityCmd {
    SetConnected {
        sender: Option<PrioritySender>,
    },
    UpdateConfig {
        config: ContinuityConfig,
    },
    ListNotifications {
        reply: oneshot::Sender<Result<Vec<MirroredNotification>, CommandError>>,
    },
    DismissNotification {
        key: String,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    ReplyNotification {
        key: String,
        text: String,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    InvokeNotificationAction {
        key: String,
        action_id: String,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    HandoffOpen {
        url: String,
        title: Option<String>,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    FindPhone {
        active: bool,
        duration_secs: Option<u16>,
        reply: oneshot::Sender<Result<bool, CommandError>>,
    },
    PhoneMediaStatus {
        reply: oneshot::Sender<Result<PhoneMediaState, CommandError>>,
    },
    PhoneMediaControl {
        action: String,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    RequestSync {
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
}

#[derive(Clone)]
pub struct ContinuityHandle {
    cmd_tx: mpsc::Sender<ContinuityCmd>,
    continuity_tx: mpsc::Sender<Frame>,
}

impl ContinuityHandle {
    pub fn continuity_tx(&self) -> mpsc::Sender<Frame> {
        self.continuity_tx.clone()
    }

    pub async fn set_connected(&self, sender: Option<PrioritySender>) {
        let _ = self
            .cmd_tx
            .send(ContinuityCmd::SetConnected { sender })
            .await;
    }

    pub async fn update_config(&self, config: ContinuityConfig) {
        let _ = self
            .cmd_tx
            .send(ContinuityCmd::UpdateConfig { config })
            .await;
    }

    pub async fn list_notifications(&self) -> Result<Vec<MirroredNotification>, CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::ListNotifications { reply: reply_tx })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn dismiss_notification(&self, key: String) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::DismissNotification {
                key,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn reply_notification(&self, key: String, text: String) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::ReplyNotification {
                key,
                text,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn invoke_notification_action(
        &self,
        key: String,
        action_id: String,
    ) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::InvokeNotificationAction {
                key,
                action_id,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn handoff_open(
        &self,
        url: String,
        title: Option<String>,
    ) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::HandoffOpen {
                url,
                title,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn find_phone(
        &self,
        active: bool,
        duration_secs: Option<u16>,
    ) -> Result<bool, CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::FindPhone {
                active,
                duration_secs,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn phone_media_status(&self) -> Result<PhoneMediaState, CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::PhoneMediaStatus { reply: reply_tx })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn phone_media_control(&self, action: String) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::PhoneMediaControl {
                action,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }

    pub async fn request_sync(&self) -> Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ContinuityCmd::RequestSync { reply: reply_tx })
            .await
            .is_err()
        {
            return Err(CommandError::internal("continuity worker unavailable"));
        }
        reply_rx
            .await
            .unwrap_or_else(|_| Err(CommandError::internal("continuity worker dropped reply")))
    }
}

pub fn validate_handoff_url(raw: &str, allow_mobile_schemes: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("handoff URL cannot be empty".to_string());
    }
    if trimmed.len() > 2048 {
        return Err("handoff URL exceeds 2048 bytes".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("handoff URL cannot start with '-'".to_string());
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("handoff URL contains whitespace or control characters".to_string());
    }

    let Some(colon_idx) = trimmed.find(':') else {
        return Err("handoff URL must include a scheme".to_string());
    };
    if colon_idx == 0 || colon_idx + 1 >= trimmed.len() {
        return Err("handoff URL has empty scheme or target".to_string());
    }

    let raw_scheme = &trimmed[..colon_idx];
    let mut scheme_bytes = raw_scheme.bytes();
    let Some(first) = scheme_bytes.next() else {
        return Err("handoff URL has empty scheme".to_string());
    };
    if !first.is_ascii_alphabetic()
        || !scheme_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return Err("handoff URL has invalid scheme characters".to_string());
    }

    let scheme = raw_scheme.to_ascii_lowercase();
    let allowed = if allow_mobile_schemes {
        matches!(
            scheme.as_str(),
            "http" | "https" | "mailto" | "tel" | "geo"
        )
    } else {
        matches!(scheme.as_str(), "http" | "https" | "mailto")
    };
    if !allowed {
        return Err(format!("disallowed handoff URL scheme '{scheme}'"));
    }

    let ssp = &trimmed[colon_idx + 1..];
    match scheme.as_str() {
        "http" | "https" => {
            let Some(after_slashes) = ssp.strip_prefix("//") else {
                return Err(format!("'{scheme}' URL must contain '://'"));
            };
            let authority = after_slashes
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("");
            let host_port = authority.rsplit('@').next().unwrap_or("");
            if host_port.is_empty() {
                return Err(format!("'{scheme}' URL must contain a non-empty host"));
            }
            if host_port.starts_with('[') {
                let Some(end_bracket) = host_port.find(']') else {
                    return Err("unclosed IPv6 host literal".to_string());
                };
                if end_bracket <= 1 {
                    return Err("empty IPv6 host literal".to_string());
                }
                let rest = &host_port[end_bracket + 1..];
                if !rest.is_empty() && !rest.starts_with(':') {
                    return Err("invalid authority suffix after IPv6 host".to_string());
                }
            } else {
                let host = host_port.split(':').next().unwrap_or("");
                if host.is_empty() {
                    return Err(format!("'{scheme}' URL must contain a non-empty host"));
                }
            }
        }
        "mailto" | "tel" | "geo" => {
            if ssp.starts_with("//") {
                return Err(format!("'{scheme}' URL cannot start with '//'"));
            }
            if ssp.is_empty() {
                return Err(format!("'{scheme}' URL must contain a non-empty target"));
            }
        }
        _ => unreachable!(),
    }

    Ok(format!("{scheme}:{ssp}"))
}

pub fn validate_phone_media_action(raw: &str) -> Result<&'static str, CommandError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "play_pause" => Ok("play_pause"),
        "next" => Ok("next"),
        "prev" => Ok("prev"),
        "volume_up" => Ok("volume_up"),
        "volume_down" => Ok("volume_down"),
        "mute" => Ok("mute"),
        _ => Err(CommandError::invalid_params(
            "params.action must be one of: play_pause, next, prev, volume_up, volume_down, mute",
        )),
    }
}

pub fn allocate_continuity_stream_id(counter: &AtomicU16) -> u16 {
    loop {
        let cur = counter.load(Ordering::Relaxed);
        let normalized = if !(CONTINUITY_STREAM_ID_MIN..=CONTINUITY_STREAM_ID_MAX).contains(&cur) {
            CONTINUITY_STREAM_ID_MIN
        } else {
            cur
        };
        let next = if normalized >= CONTINUITY_STREAM_ID_MAX {
            CONTINUITY_STREAM_ID_MIN
        } else {
            normalized + 1
        };
        if counter
            .compare_exchange(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return normalized;
        }
    }
}

pub async fn send_continuity_payload(
    sender: &PrioritySender,
    stream_id: u16,
    data: &[u8],
) -> Result<(), CommandError> {
    if data.len() > MAX_CONTINUITY_MSG_BYTES {
        return Err(CommandError::invalid_params(format!(
            "continuity payload {} bytes exceeds {} byte limit",
            data.len(),
            MAX_CONTINUITY_MSG_BYTES
        )));
    }

    if data.is_empty() {
        let frame = Frame::new(
            CHANNEL_CONTINUITY,
            stream_id,
            FLAG_START | FLAG_END | FLAG_URGENT,
            0,
            BytesMut::new(),
        );
        sender
            .send(frame, OutgoingPriority::High)
            .await
            .map_err(|_| CommandError::not_connected())?;
        return Ok(());
    }

    let mut offset = 0usize;
    let mut seq = 0u32;
    while offset < data.len() {
        let end = (offset + MAX_PAYLOAD_SIZE).min(data.len());
        let mut flags = FLAG_URGENT;
        if offset == 0 {
            flags |= FLAG_START;
        }
        if end >= data.len() {
            flags |= FLAG_END;
        }
        let frame = Frame::new(
            CHANNEL_CONTINUITY,
            stream_id,
            flags,
            seq,
            BytesMut::from(&data[offset..end]),
        );
        if sender.send(frame, OutgoingPriority::High).await.is_err() {
            if seq > 0 {
                let _ = sender.try_send_high(Frame::new(
                    CHANNEL_CONTINUITY,
                    stream_id,
                    FLAG_ABORT | FLAG_URGENT,
                    0,
                    BytesMut::new(),
                ));
            }
            return Err(CommandError::not_connected());
        }
        offset = end;
        seq += 1;
    }
    Ok(())
}

struct InboundContinuityStream {
    expected_seq: u32,
    buf: BytesMut,
}

pub struct ContinuityWorker {
    config: ContinuityConfig,
    events_tx: broadcast::Sender<IpcEvent>,
    session_dbus: Option<zbus::Connection>,
    compositor: Option<Arc<dyn CompositorBackend>>,
    echo_suppressor: Option<Arc<EchoSuppressor>>,
    sender: Option<PrioritySender>,
    next_stream_id: Arc<AtomicU16>,
    inbound_streams: HashMap<u16, InboundContinuityStream>,
    notifications: HashMap<String, MirroredNotification>,
    key_to_desktop_id: HashMap<String, u32>,
    desktop_id_to_key: HashMap<u32, String>,
    desktop_id_to_otp: HashMap<u32, String>,
    last_auto_copied_otp: Option<(String, String)>,
    phone_media: PhoneMediaState,
    find_phone_active: bool,
}

impl ContinuityWorker {
    pub fn new(
        config: ContinuityConfig,
        events_tx: broadcast::Sender<IpcEvent>,
        session_dbus: Option<zbus::Connection>,
    ) -> Self {
        Self::new_with_clipboard(config, events_tx, session_dbus, None, None)
    }

    pub fn new_with_clipboard(
        config: ContinuityConfig,
        events_tx: broadcast::Sender<IpcEvent>,
        session_dbus: Option<zbus::Connection>,
        compositor: Option<Arc<dyn CompositorBackend>>,
        echo_suppressor: Option<Arc<EchoSuppressor>>,
    ) -> Self {
        Self {
            config,
            events_tx,
            session_dbus,
            compositor,
            echo_suppressor,
            sender: None,
            next_stream_id: Arc::new(AtomicU16::new(CONTINUITY_STREAM_ID_MIN)),
            inbound_streams: HashMap::new(),
            notifications: HashMap::new(),
            key_to_desktop_id: HashMap::new(),
            desktop_id_to_key: HashMap::new(),
            desktop_id_to_otp: HashMap::new(),
            last_auto_copied_otp: None,
            phone_media: PhoneMediaState::default(),
            find_phone_active: false,
        }
    }

    async fn copy_otp_to_pc_clipboard(&self, code: &str) -> bool {
        let Some(comp) = self.compositor.as_ref() else {
            return false;
        };
        let bytes = code.as_bytes();
        if let Some(sup) = self.echo_suppressor.as_ref() {
            let hash = compute_clipboard_echo_hash(true, bytes.len() as u64, bytes, &[]);
            sup.record(hash);
        }
        match comp
            .set_clipboard(ClipboardPayload::Memory {
                mime: "text/plain;charset=utf-8".to_string(),
                data: bytes.to_vec(),
            })
            .await
        {
            Ok(()) => true,
            Err(err) => {
                warn!(error = %err, "failed to copy OTP code to PC clipboard");
                false
            }
        }
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<ContinuityCmd>,
        mut frame_rx: mpsc::Receiver<Frame>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut dbus_stream = self.subscribe_dbus_signals().await;

        loop {
            tokio::select! {
                biased;

                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }

                maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                    Some(cmd) => self.handle_cmd(cmd).await,
                    None => break,
                },

                maybe_frame = frame_rx.recv() => match maybe_frame {
                    Some(frame) => self.handle_inbound_frame(frame).await,
                    None => break,
                },

                dbus_msg = async {
                    match dbus_stream.as_mut() {
                        Some(stream) => stream.next().await,
                        None => std::future::pending().await,
                    }
                } => match dbus_msg {
                    Some(Ok(msg)) => self.handle_dbus_signal(&msg).await,
                    Some(Err(err)) => {
                        debug!(error = %err, "desktop notification signal stream error");
                    }
                    None => {
                        debug!("desktop notification signal stream closed");
                        dbus_stream = None;
                    }
                },
            }
        }

        self.clear_all_desktop_notifications();
    }

    async fn subscribe_dbus_signals(&self) -> Option<MessageStream> {
        let conn = self.session_dbus.as_ref()?;
        let rule = match MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(NOTIFY_DBUS_IFACE)
            .and_then(|b| b.path(NOTIFY_DBUS_PATH))
            .map(|b| b.build())
        {
            Ok(rule) => rule,
            Err(err) => {
                debug!(error = %err, "failed to build org.freedesktop.Notifications match rule");
                return None;
            }
        };

        match MessageStream::for_match_rule(rule, conn, Some(32)).await {
            Ok(stream) => Some(stream),
            Err(err) => {
                debug!(error = %err, "failed to subscribe to org.freedesktop.Notifications signals");
                None
            }
        }
    }

    fn sorted_notifications(&self) -> Vec<MirroredNotification> {
        let mut list: Vec<MirroredNotification> = self.notifications.values().cloned().collect();
        list.sort_by(|a, b| {
            b.timestamp_ms
                .cmp(&a.timestamp_ms)
                .then_with(|| a.key.cmp(&b.key))
        });
        list
    }

    async fn send_json_message(&self, opcode: u8, value: &serde_json::Value) -> Result<(), CommandError> {
        let Some(sender) = &self.sender else {
            return Err(CommandError::not_connected());
        };
        let body = serde_json::to_vec(value)
            .map_err(|err| CommandError::internal(format!("failed to encode continuity JSON: {err}")))?;
        let mut payload = BytesMut::with_capacity(1 + body.len());
        payload.put_u8(opcode);
        payload.extend_from_slice(&body);
        let sid = allocate_continuity_stream_id(&self.next_stream_id);
        send_continuity_payload(sender, sid, &payload).await
    }

    fn send_abort(&self, stream_id: u16) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send_high(Frame::new(
                CHANNEL_CONTINUITY,
                stream_id,
                FLAG_ABORT | FLAG_URGENT,
                0,
                BytesMut::new(),
            ));
        }
    }

    fn clear_all_desktop_notifications(&mut self) {
        let desktop_ids: Vec<u32> = self.desktop_id_to_key.keys().copied().collect();
        self.key_to_desktop_id.clear();
        self.desktop_id_to_key.clear();
        self.desktop_id_to_otp.clear();
        if let Some(conn) = &self.session_dbus {
            for desktop_id in desktop_ids {
                let conn = conn.clone();
                tokio::spawn(async move {
                    notify::close_notification(&conn, desktop_id).await;
                });
            }
        }
    }

    fn remove_desktop_mapping_by_key(&mut self, key: &str) -> Option<u32> {
        let desktop_id = self.key_to_desktop_id.remove(key)?;
        if self.desktop_id_to_key.get(&desktop_id).map(String::as_str) == Some(key) {
            self.desktop_id_to_key.remove(&desktop_id);
        }
        self.desktop_id_to_otp.remove(&desktop_id);
        Some(desktop_id)
    }

    fn spawn_close_desktop_id(&self, desktop_id: u32) {
        if let Some(conn) = &self.session_dbus {
            let conn = conn.clone();
            tokio::spawn(async move {
                notify::close_notification(&conn, desktop_id).await;
            });
        }
    }

    async fn mirror_notification_to_desktop(&mut self, notif: &MirroredNotification) {
        if !self.config.notifications_enabled {
            return;
        }
        let Some(conn) = self.session_dbus.clone() else {
            return;
        };

        let title = notif.title.trim();
        let text = notif.text.trim();
        let sub_text = notif
            .sub_text
            .as_deref()
            .map(str::trim)
            .unwrap_or("");

        let (summary, body) = if !title.is_empty() {
            let body = if !text.is_empty() { text } else { sub_text };
            (title, body)
        } else if !text.is_empty() {
            (text, sub_text)
        } else if !sub_text.is_empty() {
            (sub_text, "")
        } else {
            return;
        };

        let app_name = if !notif.app_name.trim().is_empty() {
            notif.app_name.trim()
        } else if !notif.package.trim().is_empty() {
            notif.package.trim()
        } else {
            "Android"
        };

        let otp_code = extract_otp_code(&notif.title, &notif.text);
        let mut actions: Vec<(&str, &str)> = Vec::new();
        if otp_code.is_some() {
            actions.push(("controid_copy_otp", "Copy OTP"));
        }
        for act in &notif.actions {
            if actions.len() >= MAX_DESKTOP_NOTIFICATION_ACTIONS {
                break;
            }
            let id = act.id.trim();
            let label = act.label.trim();
            if !id.is_empty() && !label.is_empty() {
                actions.push((id, label));
            }
        }

        let replaces_id = self.key_to_desktop_id.get(&notif.key).copied().unwrap_or(0);
        if let Some(desktop_id) =
            notify::notify_mirror(&conn, app_name, replaces_id, summary, body, &actions, 1).await
            && desktop_id != 0
        {
            if let Some(prev_id) = self.key_to_desktop_id.insert(notif.key.clone(), desktop_id)
                && prev_id != desktop_id
            {
                self.desktop_id_to_key.remove(&prev_id);
                self.desktop_id_to_otp.remove(&prev_id);
            }
            self.desktop_id_to_key.insert(desktop_id, notif.key.clone());
            if let Some(code) = otp_code {
                self.desktop_id_to_otp.insert(desktop_id, code);
            } else {
                self.desktop_id_to_otp.remove(&desktop_id);
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: ContinuityCmd) {
        match cmd {
            ContinuityCmd::SetConnected { sender } => {
                self.inbound_streams.clear();
                match sender {
                    Some(tx) => {
                        self.sender = Some(tx);
                        if let Err(err) = self.send_json_message(CONT_NOTIF_SYNC_REQ, &json!({})).await
                        {
                            debug!(error = %err.message, "failed to send initial CONT_NOTIF_SYNC_REQ");
                        }
                    }
                    None => {
                        self.sender = None;
                        let had_notifications = !self.notifications.is_empty();
                        let was_find_phone = self.find_phone_active;
                        let had_media = self.phone_media != PhoneMediaState::default();

                        self.notifications.clear();
                        self.clear_all_desktop_notifications();
                        self.last_auto_copied_otp = None;
                        self.find_phone_active = false;
                        self.phone_media = PhoneMediaState::default();

                        if had_notifications {
                            let _ = self.events_tx.send(IpcEvent {
                                event: "notification.snapshot".to_string(),
                                data: json!({ "notifications": [] }),
                            });
                        }
                        if was_find_phone {
                            let _ = self.events_tx.send(IpcEvent {
                                event: "device.find_phone_state".to_string(),
                                data: json!({ "active": false }),
                            });
                        }
                        if had_media && let Ok(media_json) = serde_json::to_value(&self.phone_media) {
                            let _ = self.events_tx.send(IpcEvent {
                                event: "phone.media_changed".to_string(),
                                data: media_json,
                            });
                        }
                    }
                }
            }

            ContinuityCmd::UpdateConfig { config } => {
                let was_notif_enabled = self.config.notifications_enabled;
                let was_media_enabled = self.config.sync_phone_media;
                self.config = config;

                if was_notif_enabled && !self.config.notifications_enabled {
                    self.clear_all_desktop_notifications();
                } else if !was_notif_enabled && self.config.notifications_enabled {
                    let current = self.sorted_notifications();
                    for notif in current {
                        self.mirror_notification_to_desktop(&notif).await;
                    }
                }

                if was_media_enabled
                    && !self.config.sync_phone_media
                    && self.phone_media != PhoneMediaState::default()
                {
                    self.phone_media = PhoneMediaState::default();
                    if let Ok(media_json) = serde_json::to_value(&self.phone_media) {
                        let _ = self.events_tx.send(IpcEvent {
                            event: "phone.media_changed".to_string(),
                            data: media_json,
                        });
                    }
                }
            }

            ContinuityCmd::ListNotifications { reply } => {
                let _ = reply.send(Ok(self.sorted_notifications()));
            }

            ContinuityCmd::DismissNotification { key, reply } => {
                if key.trim().is_empty() {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "notification key cannot be empty",
                    )));
                    return;
                }
                let res = self
                    .send_json_message(CONT_NOTIF_DISMISS, &json!({ "key": key }))
                    .await;
                if res.is_ok() {
                    if let Some(desktop_id) = self.remove_desktop_mapping_by_key(&key) {
                        self.spawn_close_desktop_id(desktop_id);
                    }
                    if self.notifications.remove(&key).is_some() {
                        let _ = self.events_tx.send(IpcEvent {
                            event: "notification.removed".to_string(),
                            data: json!({ "key": key }),
                        });
                    }
                }
                let _ = reply.send(res);
            }

            ContinuityCmd::ReplyNotification { key, text, reply } => {
                if key.trim().is_empty() || text.trim().is_empty() {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "notification key and reply text must be non-blank",
                    )));
                    return;
                }
                let res = self
                    .send_json_message(CONT_NOTIF_REPLY, &json!({ "key": key, "text": text }))
                    .await;
                let _ = reply.send(res);
            }

            ContinuityCmd::InvokeNotificationAction {
                key,
                action_id,
                reply,
            } => {
                if key.trim().is_empty() || action_id.trim().is_empty() {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "notification key and action_id must be non-empty",
                    )));
                    return;
                }
                let res = self
                    .send_json_message(
                        CONT_NOTIF_ACTION,
                        &json!({ "key": key, "action_id": action_id }),
                    )
                    .await;
                let _ = reply.send(res);
            }

            ContinuityCmd::HandoffOpen { url, title, reply } => {
                let validated_url = match validate_handoff_url(&url, true) {
                    Ok(u) => u,
                    Err(msg) => {
                        let _ = reply.send(Err(CommandError::invalid_params(msg)));
                        return;
                    }
                };
                let clean_title = title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty());
                let res = self
                    .send_json_message(
                        CONT_HANDOFF_TO_PHONE,
                        &json!({ "url": validated_url, "title": clean_title }),
                    )
                    .await;
                let _ = reply.send(res);
            }

            ContinuityCmd::FindPhone {
                active,
                duration_secs,
                reply,
            } => {
                let secs = duration_secs
                    .unwrap_or(FIND_PHONE_DEFAULT_DURATION_SECS)
                    .clamp(FIND_PHONE_MIN_DURATION_SECS, FIND_PHONE_MAX_DURATION_SECS);
                let res = self
                    .send_json_message(
                        CONT_FIND_PHONE,
                        &json!({ "active": active, "duration_secs": secs }),
                    )
                    .await
                    .map(|()| {
                        self.find_phone_active = active;
                        active
                    });
                let _ = reply.send(res);
            }

            ContinuityCmd::PhoneMediaStatus { reply } => {
                let _ = reply.send(Ok(self.phone_media.clone()));
            }

            ContinuityCmd::PhoneMediaControl { action, reply } => {
                let canonical = match validate_phone_media_action(&action) {
                    Ok(a) => a,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
                let res = self
                    .send_json_message(CONT_PHONE_MEDIA_CONTROL, &json!({ "action": canonical }))
                    .await;
                let _ = reply.send(res);
            }

            ContinuityCmd::RequestSync { reply } => {
                let res = self.send_json_message(CONT_NOTIF_SYNC_REQ, &json!({})).await;
                let _ = reply.send(res);
            }
        }
    }

    async fn handle_inbound_frame(&mut self, frame: Frame) {
        if frame.channel_id != CHANNEL_CONTINUITY || frame.stream_id == 0 {
            return;
        }
        let sid = frame.stream_id;

        if (frame.flags & FLAG_ABORT) != 0 {
            self.inbound_streams.remove(&sid);
            return;
        }

        let complete_payload = if (frame.flags & FLAG_START) != 0 {
            if frame.sequence_number != 0 || self.inbound_streams.contains_key(&sid) {
                self.inbound_streams.remove(&sid);
                self.send_abort(sid);
                return;
            }
            if frame.payload.len() > MAX_CONTINUITY_MSG_BYTES {
                self.send_abort(sid);
                return;
            }
            if (frame.flags & FLAG_END) != 0 {
                Some(frame.payload)
            } else {
                self.inbound_streams.insert(
                    sid,
                    InboundContinuityStream {
                        expected_seq: 1,
                        buf: frame.payload,
                    },
                );
                None
            }
        } else {
            let Some(st) = self.inbound_streams.get_mut(&sid) else {
                return;
            };
            if frame.sequence_number != st.expected_seq {
                self.inbound_streams.remove(&sid);
                self.send_abort(sid);
                return;
            }
            if st.buf.len().saturating_add(frame.payload.len()) > MAX_CONTINUITY_MSG_BYTES {
                self.inbound_streams.remove(&sid);
                self.send_abort(sid);
                return;
            }
            st.buf.extend_from_slice(&frame.payload);
            st.expected_seq = st.expected_seq.saturating_add(1);
            if (frame.flags & FLAG_END) != 0 {
                self.inbound_streams.remove(&sid).map(|s| s.buf)
            } else {
                None
            }
        };

        if let Some(payload) = complete_payload {
            self.process_message(&payload).await;
        }
    }

    async fn process_message(&mut self, payload: &[u8]) {
        let Some((&opcode, body)) = payload.split_first() else {
            return;
        };

        match opcode {
            CONT_NOTIF_POSTED => {
                let Ok(notif) = serde_json::from_slice::<MirroredNotification>(body) else {
                    debug!("ignoring malformed CONT_NOTIF_POSTED JSON");
                    return;
                };
                if notif.key.trim().is_empty() {
                    return;
                }
                self.notifications.insert(notif.key.clone(), notif.clone());
                self.mirror_notification_to_desktop(&notif).await;
                if let Some(code) = extract_otp_code(&notif.title, &notif.text) {
                    let pair = (notif.key.clone(), code.clone());
                    if self.last_auto_copied_otp.as_ref() != Some(&pair) {
                        self.last_auto_copied_otp = Some(pair);
                        let auto_copied = if self.config.auto_copy_otp {
                            self.copy_otp_to_pc_clipboard(&code).await
                        } else {
                            false
                        };
                        let _ = self.events_tx.send(IpcEvent {
                            event: "otp.detected".to_string(),
                            data: json!({
                                "key": notif.key,
                                "app_name": notif.app_name,
                                "code": code,
                                "auto_copied": auto_copied,
                            }),
                        });
                    }
                }
                if let Ok(data) = serde_json::to_value(&notif) {
                    let _ = self.events_tx.send(IpcEvent {
                        event: "notification.posted".to_string(),
                        data,
                    });
                }
            }

            CONT_NOTIF_REMOVED => {
                let Ok(removed) = serde_json::from_slice::<KeyOnlyPayload>(body) else {
                    debug!("ignoring malformed CONT_NOTIF_REMOVED JSON");
                    return;
                };
                if removed.key.trim().is_empty() {
                    return;
                }
                self.notifications.remove(&removed.key);
                if self
                    .last_auto_copied_otp
                    .as_ref()
                    .is_some_and(|(k, _)| k == &removed.key)
                {
                    self.last_auto_copied_otp = None;
                }
                if let Some(desktop_id) = self.remove_desktop_mapping_by_key(&removed.key) {
                    self.spawn_close_desktop_id(desktop_id);
                }
                let _ = self.events_tx.send(IpcEvent {
                    event: "notification.removed".to_string(),
                    data: json!({ "key": removed.key }),
                });
            }

            CONT_NOTIF_SNAPSHOT => {
                let Ok(snap) = serde_json::from_slice::<SnapshotPayload>(body) else {
                    debug!("ignoring malformed CONT_NOTIF_SNAPSHOT JSON");
                    return;
                };

                let prev_notifications = std::mem::take(&mut self.notifications);
                let mut next_notifications = HashMap::new();
                for notif in snap.notifications {
                    if notif.key.trim().is_empty() {
                        continue;
                    }
                    next_notifications.insert(notif.key.clone(), notif);
                }

                let new_keys: HashSet<String> = next_notifications.keys().cloned().collect();
                let stale_keys: Vec<String> = self
                    .key_to_desktop_id
                    .keys()
                    .filter(|k| !new_keys.contains(*k))
                    .cloned()
                    .collect();
                for stale_key in stale_keys {
                    if let Some(desktop_id) = self.remove_desktop_mapping_by_key(&stale_key) {
                        self.spawn_close_desktop_id(desktop_id);
                    }
                }

                self.notifications = next_notifications;
                let sorted = self.sorted_notifications();

                if self.config.notifications_enabled && self.session_dbus.is_some() {
                    for notif in &sorted {
                        let changed = prev_notifications.get(&notif.key) != Some(notif);
                        let unmapped = !self.key_to_desktop_id.contains_key(&notif.key);
                        if changed || unmapped {
                            self.mirror_notification_to_desktop(notif).await;
                        }
                    }
                }

                let _ = self.events_tx.send(IpcEvent {
                    event: "notification.snapshot".to_string(),
                    data: json!({ "notifications": sorted }),
                });
            }

            CONT_HANDOFF_FROM_PHONE => {
                let Ok(handoff) = serde_json::from_slice::<HandoffPayload>(body) else {
                    debug!("ignoring malformed CONT_HANDOFF_FROM_PHONE JSON");
                    return;
                };
                let validated_url = match validate_handoff_url(&handoff.url, false) {
                    Ok(url) => url,
                    Err(reason) => {
                        warn!(reason = %reason, "rejected unsafe handoff URL from Android");
                        return;
                    }
                };
                let clean_title = handoff
                    .title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty());

                let opened = if self.config.auto_open_handoff_urls {
                    open_url_detached(&validated_url)
                } else {
                    false
                };

                let _ = self.events_tx.send(IpcEvent {
                    event: "handoff.received".to_string(),
                    data: json!({
                        "url": validated_url,
                        "title": clean_title,
                        "opened": opened,
                    }),
                });
            }

            CONT_PHONE_MEDIA_STATE => {
                if !self.config.sync_phone_media {
                    return;
                }
                let Ok(mut state) = serde_json::from_slice::<PhoneMediaState>(body) else {
                    debug!("ignoring malformed CONT_PHONE_MEDIA_STATE JSON");
                    return;
                };
                state.volume_pct = state.volume_pct.min(100);
                let was_playing = self.phone_media.playing;
                self.phone_media = state.clone();
                if let Ok(data) = serde_json::to_value(&state) {
                    let _ = self.events_tx.send(IpcEvent {
                        event: "phone.media_changed".to_string(),
                        data,
                    });
                }
                if !was_playing && state.playing && self.config.auto_pause_pc_media {
                    let events_tx = self.events_tx.clone();
                    let phone_title = state.title.clone();
                    tokio::spawn(async move {
                        let paused = tokio::task::spawn_blocking(
                            hyprland_client::pause_active_media_player,
                        )
                        .await
                        .unwrap_or(false);
                        if paused {
                            let _ = events_tx.send(IpcEvent {
                                event: "media.pc_auto_paused".to_string(),
                                data: json!({ "phone_title": phone_title }),
                            });
                        }
                    });
                }
            }

            CONT_FIND_PHONE_STATE => {
                let Ok(state) = serde_json::from_slice::<FindPhoneStatePayload>(body) else {
                    debug!("ignoring malformed CONT_FIND_PHONE_STATE JSON");
                    return;
                };
                self.find_phone_active = state.active;
                let _ = self.events_tx.send(IpcEvent {
                    event: "device.find_phone_state".to_string(),
                    data: json!({ "active": state.active }),
                });
            }

            other => {
                debug!(opcode = other, "ignoring unknown continuity opcode");
            }
        }
    }

    async fn handle_dbus_signal(&mut self, msg: &zbus::Message) {
        let header = msg.header();
        let Some(member) = header.member().map(|m| m.as_str()) else {
            return;
        };

        match member {
            "NotificationClosed" => {
                let Ok((desktop_id, reason)) = msg.body().deserialize::<(u32, u32)>() else {
                    return;
                };
                self.desktop_id_to_otp.remove(&desktop_id);
                let Some(key) = self.desktop_id_to_key.remove(&desktop_id) else {
                    return;
                };
                if self.key_to_desktop_id.get(&key) == Some(&desktop_id) {
                    self.key_to_desktop_id.remove(&key);
                }

                // CRITICAL: ONLY forward dismissal to Android when reason == 2 (user dismissed).
                // reason == 1 is timeout expiry and reason == 3 is programmatic CloseNotification.
                if reason == 2 {
                    if self.sender.is_some() {
                        let _ = self
                            .send_json_message(CONT_NOTIF_DISMISS, &json!({ "key": key }))
                            .await;
                    }
                    if self.notifications.remove(&key).is_some() {
                        let _ = self.events_tx.send(IpcEvent {
                            event: "notification.removed".to_string(),
                            data: json!({ "key": key }),
                        });
                    }
                }
            }

            "ActionInvoked" => {
                let Ok((desktop_id, action_key)) = msg.body().deserialize::<(u32, String)>() else {
                    return;
                };
                let Some(key) = self.desktop_id_to_key.get(&desktop_id).cloned() else {
                    return;
                };

                if action_key == "controid_copy_otp" {
                    let code = self.desktop_id_to_otp.get(&desktop_id).cloned().or_else(|| {
                        self.notifications
                            .get(&key)
                            .and_then(|n| extract_otp_code(&n.title, &n.text))
                    });
                    if let Some(code) = code {
                        self.copy_otp_to_pc_clipboard(&code).await;
                    }
                } else if action_key == "dismiss" {
                    self.desktop_id_to_key.remove(&desktop_id);
                    self.desktop_id_to_otp.remove(&desktop_id);
                    if self.key_to_desktop_id.get(&key) == Some(&desktop_id) {
                        self.key_to_desktop_id.remove(&key);
                    }
                    if self.sender.is_some() {
                        let _ = self
                            .send_json_message(CONT_NOTIF_DISMISS, &json!({ "key": key }))
                            .await;
                    }
                    if self.notifications.remove(&key).is_some() {
                        let _ = self.events_tx.send(IpcEvent {
                            event: "notification.removed".to_string(),
                            data: json!({ "key": key }),
                        });
                    }
                    self.spawn_close_desktop_id(desktop_id);
                } else if !action_key.trim().is_empty() && self.sender.is_some() {
                    let _ = self
                        .send_json_message(
                            CONT_NOTIF_ACTION,
                            &json!({ "key": key, "action_id": action_key }),
                        )
                        .await;
                }
            }

            _ => {}
        }
    }
}

fn is_word_boundary_char(ch: char) -> bool {
    !ch.is_alphanumeric()
}

fn contains_phrase_with_boundary(lower: &str, phrase: &str, require_end_boundary: bool) -> bool {
    let mut start = 0;
    while let Some(rel) = lower[start..].find(phrase) {
        let idx = start + rel;
        let end = idx + phrase.len();
        let start_ok = lower[..idx]
            .chars()
            .next_back()
            .is_none_or(is_word_boundary_char);
        let end_ok = !require_end_boundary
            || lower[end..]
                .chars()
                .next()
                .is_none_or(is_word_boundary_char);
        if start_ok && end_ok {
            return true;
        }
        start = idx + phrase.chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn has_otp_keyword(text: &str) -> bool {
    let lower = text.to_lowercase();
    const EXACT_WORDS: &[&str] = &["otp", "2fa", "mfa", "pin"];
    if EXACT_WORDS
        .iter()
        .any(|kw| contains_phrase_with_boundary(&lower, kw, true))
    {
        return true;
    }
    if contains_phrase_with_boundary(&lower, "code", true)
        || contains_phrase_with_boundary(&lower, "codes", true)
    {
        return true;
    }
    const PREFIX_KEYWORDS: &[&str] = &[
        "verification",
        "verify",
        "passcode",
        "security code",
        "login code",
        "one-time",
        "token",
        "confirm",
        "sign-in",
        "sign in",
        "código",
        "codigo",
        "verificación",
        "verificacion",
        "clave",
        "acceso",
        "seguridad",
        "confirmación",
        "confirmacion",
        "autenticación",
        "autenticacion",
        "un solo uso",
    ];
    PREFIX_KEYWORDS
        .iter()
        .any(|kw| contains_phrase_with_boundary(&lower, kw, false))
}

fn mask_urls(chars: &mut [char]) {
    let n = chars.len();
    let mut i = 0;
    while i < n {
        let is_http = i + 7 <= n
            && chars[i..i + 7]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .eq("http://".chars());
        let is_https = i + 8 <= n
            && chars[i..i + 8]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .eq("https://".chars());
        if (is_http || is_https) && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            while i < n
                && !chars[i].is_whitespace()
                && !matches!(chars[i], ')' | ']' | '>' | '"' | '\'')
            {
                chars[i] = ' ';
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

fn is_forbidden_adjacent(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(ch, '$' | '€' | '£' | '%' | '+' | '/' | '@' | '_' | '-')
}

fn is_valid_leading_boundary(chars: &[char], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = chars[start - 1];
    !is_forbidden_adjacent(prev) && !matches!(prev, '.' | ',')
}

fn is_valid_trailing_boundary(chars: &[char], end: usize) -> bool {
    if end >= chars.len() {
        return true;
    }
    let next = chars[end];
    if is_forbidden_adjacent(next) {
        return false;
    }
    if matches!(next, '.' | ',') {
        return chars.get(end + 1).is_none_or(|c| !c.is_alphanumeric());
    }
    true
}

fn is_preceded_by_year_override(chars: &[char], idx: usize) -> bool {
    let mut p = idx;
    while p > 0 && chars[p - 1].is_whitespace() {
        p -= 1;
    }
    if p == 0 {
        return false;
    }
    if matches!(chars[p - 1], ':' | '#') {
        return true;
    }
    let word_end = p;
    while p > 0 && chars[p - 1].is_alphanumeric() {
        p -= 1;
    }
    let word: String = chars[p..word_end].iter().collect::<String>().to_lowercase();
    matches!(word.as_str(), "code" | "código" | "codigo" | "otp" | "pin")
}

fn is_rejected_year(chars: &[char], start: usize, candidate: &str) -> bool {
    if candidate.len() != 4 {
        return false;
    }
    let Ok(year) = candidate.parse::<u32>() else {
        return false;
    };
    if !(1990..=2099).contains(&year) {
        return false;
    }
    !is_preceded_by_year_override(chars, start)
}

pub fn extract_otp_code(title: &str, text: &str) -> Option<String> {
    let combined = if title.trim().is_empty() {
        text.to_string()
    } else if text.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title}\n{text}")
    };

    if !has_otp_keyword(&combined) {
        return None;
    }

    let mut chars: Vec<char> = combined.chars().collect();
    mask_urls(&mut chars);

    let n = chars.len();
    let mut candidates: Vec<String> = Vec::new();
    let mut i = 0;

    while i < n {
        // Skip international phone expressions like +34 612345678 or +1-800-555-0199
        if chars[i] == '+' && i + 1 < n && chars[i + 1].is_ascii_digit() {
            let mut p = i + 1;
            while p < n
                && (chars[p].is_ascii_digit()
                    || (matches!(chars[p], ' ' | '-')
                        && p + 1 < n
                        && chars[p + 1].is_ascii_digit()))
            {
                p += 1;
            }
            i = p;
            continue;
        }

        // Google-style prefix G-741852
        if (chars[i] == 'G' || chars[i] == 'g')
            && i + 2 < n
            && chars[i + 1] == '-'
            && chars[i + 2].is_ascii_digit()
            && is_valid_leading_boundary(&chars, i)
        {
            let digit_start = i + 2;
            let mut digit_end = digit_start;
            while digit_end < n && chars[digit_end].is_ascii_digit() {
                digit_end += 1;
            }
            let len = digit_end - digit_start;
            if (4..=8).contains(&len) && is_valid_trailing_boundary(&chars, digit_end) {
                let code: String = chars[digit_start..digit_end].iter().collect();
                if !is_rejected_year(&chars, i, &code) {
                    candidates.push(code);
                }
            }
            i = digit_end;
            continue;
        }

        if chars[i].is_ascii_digit() {
            let start = i;
            let mut end1 = start;
            while end1 < n && chars[end1].is_ascii_digit() {
                end1 += 1;
            }
            let len1 = end1 - start;

            // Check two-part separated codes such as 123-456, 123 456, 1234-5678, 1234 5678
            if end1 + 1 < n
                && matches!(chars[end1], '-' | ' ')
                && chars[end1 + 1].is_ascii_digit()
            {
                let sep = chars[end1];
                let start2 = end1 + 1;
                let mut end2 = start2;
                while end2 < n && chars[end2].is_ascii_digit() {
                    end2 += 1;
                }
                let len2 = end2 - start2;
                let has_third = end2 + 1 < n
                    && matches!(chars[end2], '-' | ' ')
                    && chars[end2 + 1].is_ascii_digit();

                if sep == '-' || ((len1 == 3 || len1 == 4) && len1 == len2) {
                    if has_third {
                        let mut p = end2;
                        while p + 1 < n
                            && matches!(chars[p], '-' | ' ')
                            && chars[p + 1].is_ascii_digit()
                        {
                            p += 1;
                            while p < n && chars[p].is_ascii_digit() {
                                p += 1;
                            }
                        }
                        i = p;
                        continue;
                    }
                    if (3..=4).contains(&len1)
                        && len1 == len2
                        && is_valid_leading_boundary(&chars, start)
                        && is_valid_trailing_boundary(&chars, end2)
                    {
                        let mut code: String = chars[start..end1].iter().collect();
                        code.extend(&chars[start2..end2]);
                        candidates.push(code);
                    }
                    i = end2;
                    continue;
                }
            }

            if (4..=8).contains(&len1)
                && is_valid_leading_boundary(&chars, start)
                && is_valid_trailing_boundary(&chars, end1)
            {
                let code: String = chars[start..end1].iter().collect();
                if !is_rejected_year(&chars, start, &code) {
                    candidates.push(code);
                }
            }
            i = end1;
            continue;
        }

        i += 1;
    }

    candidates
        .iter()
        .find(|c| c.len() == 6)
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

fn open_url_detached(url: &str) -> bool {
    if url.starts_with('-') {
        return false;
    }
    match TokioCommand::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_child) => true,
        Err(err) => {
            warn!(error = %err, "failed to spawn xdg-open for handoff URL");
            false
        }
    }
}

pub fn spawn_continuity_worker(
    initial_config: ContinuityConfig,
    events_tx: broadcast::Sender<IpcEvent>,
    session_dbus: Option<zbus::Connection>,
    shutdown: watch::Receiver<bool>,
) -> (ContinuityHandle, JoinHandle<()>) {
    spawn_continuity_worker_with_clipboard(
        initial_config,
        events_tx,
        session_dbus,
        None,
        None,
        shutdown,
    )
}

pub fn spawn_continuity_worker_with_clipboard(
    initial_config: ContinuityConfig,
    events_tx: broadcast::Sender<IpcEvent>,
    session_dbus: Option<zbus::Connection>,
    compositor: Option<Arc<dyn CompositorBackend>>,
    echo_suppressor: Option<Arc<EchoSuppressor>>,
    shutdown: watch::Receiver<bool>,
) -> (ContinuityHandle, JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(CONTINUITY_CMD_CHANNEL_CAP);
    let (continuity_tx, frame_rx) = mpsc::channel(CONTINUITY_TX_CHANNEL_CAP);
    let worker = ContinuityWorker::new_with_clipboard(
        initial_config,
        events_tx,
        session_dbus,
        compositor,
        echo_suppressor,
    );
    let task = tokio::spawn(worker.run(cmd_rx, frame_rx, shutdown));
    (
        ContinuityHandle {
            cmd_tx,
            continuity_tx,
        },
        task,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::net::UnixStream;
    use zbus::zvariant::OwnedValue;

    fn sample_notification(key: &str, title: &str, timestamp_ms: u64) -> MirroredNotification {
        MirroredNotification {
            key: key.to_string(),
            package: "com.whatsapp".to_string(),
            app_name: "WhatsApp".to_string(),
            title: title.to_string(),
            text: "¿Nos vemos a las 8?".to_string(),
            sub_text: None,
            timestamp_ms,
            clearable: true,
            can_reply: true,
            reply_label: Some("Responder".to_string()),
            actions: vec![NotificationAction {
                id: "0".to_string(),
                label: "Marcar como leído".to_string(),
            }],
        }
    }

    fn collect_reassembled_frames(rx: &mut mpsc::Receiver<Frame>) -> Vec<(u16, u8, Vec<u8>)> {
        let mut partial: HashMap<u16, (u32, BytesMut)> = HashMap::new();
        let mut completed = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            assert_eq!(frame.channel_id, CHANNEL_CONTINUITY);
            assert!((CONTINUITY_STREAM_ID_MIN..=CONTINUITY_STREAM_ID_MAX).contains(&frame.stream_id));
            assert_ne!(frame.flags & FLAG_URGENT, 0);

            if (frame.flags & FLAG_START) != 0 && (frame.flags & FLAG_END) != 0 {
                assert_eq!(frame.sequence_number, 0);
                let (&op, body) = frame.payload.split_first().unwrap();
                completed.push((frame.stream_id, op, body.to_vec()));
            } else if (frame.flags & FLAG_START) != 0 {
                assert_eq!(frame.sequence_number, 0);
                partial.insert(frame.stream_id, (1, frame.payload));
            } else {
                let entry = partial.get_mut(&frame.stream_id).unwrap();
                assert_eq!(frame.sequence_number, entry.0);
                entry.0 += 1;
                entry.1.extend_from_slice(&frame.payload);
                if (frame.flags & FLAG_END) != 0 {
                    let (_, full) = partial.remove(&frame.stream_id).unwrap();
                    let (&op, body) = full.split_first().unwrap();
                    completed.push((frame.stream_id, op, body.to_vec()));
                }
            }
        }
        assert!(partial.is_empty());
        completed
    }

    #[tokio::test]
    async fn multiframe_reassembly_cap_and_abort_cleanup() {
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker(
            ContinuityConfig {
                notifications_enabled: false,
                auto_open_handoff_urls: false,
                sync_phone_media: true,
                ..ContinuityConfig::default()
            },
            events_tx,
            None,
            shutdown_rx,
        );

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 8);
        handle.set_connected(Some(sender)).await;
        let _sync_req = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Build a large CONT_NOTIF_SNAPSHOT (> 2 * MAX_PAYLOAD_SIZE) split into 3 chunks
        let long_text = "x".repeat(38_000);
        let mut notif = sample_notification("0|com.test|1|null|1000", "Big", 1_730_000_000_000);
        notif.text = long_text.clone();
        let body = serde_json::to_vec(&json!({ "notifications": [notif] })).unwrap();
        let mut full = Vec::with_capacity(1 + body.len());
        full.push(CONT_NOTIF_SNAPSHOT);
        full.extend_from_slice(&body);

        let chunks: Vec<&[u8]> = full.chunks(MAX_PAYLOAD_SIZE).collect();
        assert!(chunks.len() >= 3);
        let tx = handle.continuity_tx();
        for (idx, chunk) in chunks.iter().enumerate() {
            let mut flags = 0u16;
            if idx == 0 {
                flags |= FLAG_START;
            }
            if idx + 1 == chunks.len() {
                flags |= FLAG_END;
            }
            tx.send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4005,
                flags,
                idx as u32,
                BytesMut::from(*chunk),
            ))
            .await
            .unwrap();
        }

        let ev = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event, "notification.snapshot");
        assert_eq!(ev.data["notifications"][0]["text"], long_text);

        // Partial stream aborted via FLAG_ABORT must be cleaned up cleanly
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4006,
            FLAG_START,
            0,
            BytesMut::from(&[CONT_NOTIF_REMOVED][..]),
        ))
        .await
        .unwrap();
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4006,
            FLAG_ABORT,
            0,
            BytesMut::new(),
        ))
        .await
        .unwrap();
        // Late continuation after abort should be ignored
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4006,
            FLAG_END,
            1,
            BytesMut::from(&br#"{"key":"0|com.test|1|null|1000"}"#[..]),
        ))
        .await
        .unwrap();

        // Stream exceeding 256 KiB cap must emit FLAG_ABORT and clean up
        let max_chunk = vec![b'a'; MAX_PAYLOAD_SIZE];
        let num_chunks_to_exceed = (MAX_CONTINUITY_MSG_BYTES / MAX_PAYLOAD_SIZE) + 1;
        for seq in 0..num_chunks_to_exceed {
            let flags = if seq == 0 { FLAG_START } else { 0 };
            tx.send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4007,
                flags,
                seq as u32,
                BytesMut::from(max_chunk.as_slice()),
            ))
            .await
            .unwrap();
        }
        let abort_frame = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(abort_frame.channel_id, CHANNEL_CONTINUITY);
        assert_eq!(abort_frame.stream_id, 0x4007);
        assert_ne!(abort_frame.flags & FLAG_ABORT, 0);

        // Original notification from 0x4005 is still intact
        let list = handle.list_notifications().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key, "0|com.test|1|null|1000");

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn notification_state_sorting_and_disconnect_reset() {
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker(
            ContinuityConfig::default(),
            events_tx,
            None,
            shutdown_rx,
        );

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 8);
        handle.set_connected(Some(sender)).await;
        let sync_frame = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sync_frame.channel_id, CHANNEL_CONTINUITY);
        assert_eq!(sync_frame.payload[0], CONT_NOTIF_SYNC_REQ);
        assert_eq!(&sync_frame.payload[1..], b"{}");

        let tx = handle.continuity_tx();

        // Post older then newer notification
        let n_old = sample_notification("k-old", "Old", 1000);
        let n_new = sample_notification("k-new", "New", 2000);
        for n in [&n_old, &n_new] {
            let mut payload = vec![CONT_NOTIF_POSTED];
            payload.extend_from_slice(&serde_json::to_vec(n).unwrap());
            tx.send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4001,
                FLAG_START | FLAG_END,
                0,
                BytesMut::from(payload.as_slice()),
            ))
            .await
            .unwrap();
        }

        let ev1 = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.event, "notification.posted");
        assert_eq!(ev1.data["key"], "k-old");
        let ev2 = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev2.event, "notification.posted");
        assert_eq!(ev2.data["key"], "k-new");

        let list = handle.list_notifications().await.unwrap();
        assert_eq!(
            list.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["k-new", "k-old"]
        );

        // Remove k-old
        let mut rem_payload = vec![CONT_NOTIF_REMOVED];
        rem_payload.extend_from_slice(br#"{"key":"k-old"}"#);
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4002,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(rem_payload.as_slice()),
        ))
        .await
        .unwrap();

        let ev3 = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev3.event, "notification.removed");
        assert_eq!(ev3.data["key"], "k-old");
        assert_eq!(handle.list_notifications().await.unwrap().len(), 1);

        // Snapshot replaces remaining with 2 notifications
        let n1 = sample_notification("k-1", "First", 100);
        let n2 = sample_notification("k-2", "Second", 500);
        let mut snap_payload = vec![CONT_NOTIF_SNAPSHOT];
        snap_payload.extend_from_slice(&serde_json::to_vec(&json!({ "notifications": [n1, n2] })).unwrap());
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4003,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(snap_payload.as_slice()),
        ))
        .await
        .unwrap();

        let ev4 = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev4.event, "notification.snapshot");
        let list2 = handle.list_notifications().await.unwrap();
        assert_eq!(
            list2.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["k-2", "k-1"]
        );

        // Phone media & find phone state updates
        let mut media_payload = vec![CONT_PHONE_MEDIA_STATE];
        media_payload.extend_from_slice(
            &serde_json::to_vec(&json!({
                "playing": true,
                "title": "Track",
                "artist": "Artist",
                "album": "Album",
                "app": "Spotify",
                "volume_pct": 65,
                "muted": false
            }))
            .unwrap(),
        );
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4004,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(media_payload.as_slice()),
        ))
        .await
        .unwrap();
        let _ = events_rx.recv().await.unwrap();

        let mut fp_payload = vec![CONT_FIND_PHONE_STATE];
        fp_payload.extend_from_slice(br#"{"active":true}"#);
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4005,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(fp_payload.as_slice()),
        ))
        .await
        .unwrap();
        let _ = events_rx.recv().await.unwrap();

        // Disconnect clears everything and emits sync events
        handle.set_connected(None).await;
        assert!(handle.list_notifications().await.unwrap().is_empty());
        assert_eq!(
            handle.phone_media_status().await.unwrap(),
            PhoneMediaState::default()
        );

        let mut seen_events = Vec::new();
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            seen_events.push((ev.event, ev.data));
        }
        assert!(seen_events.iter().any(|(e, d)| e == "notification.snapshot" && d["notifications"] == json!([])));
        assert!(seen_events.iter().any(|(e, d)| e == "device.find_phone_state" && d["active"] == false));
        assert!(seen_events.iter().any(|(e, d)| e == "phone.media_changed" && d["playing"] == false));

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn outbound_framing_and_media_action_validation() {
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker(
            ContinuityConfig::default(),
            events_tx,
            None,
            shutdown_rx,
        );

        // Disconnected errors with 5001
        let err = handle.dismiss_notification("k1".to_string()).await.unwrap_err();
        assert_eq!(err, CommandError::not_connected());

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(64, 8);
        handle.set_connected(Some(sender)).await;
        // Drain initial sync req
        let _ = high_rx.recv().await.unwrap();

        handle.dismiss_notification("k-1".to_string()).await.unwrap();
        handle
            .reply_notification("k-2".to_string(), "On my way".to_string())
            .await
            .unwrap();
        handle
            .invoke_notification_action("k-3".to_string(), "mark_read".to_string())
            .await
            .unwrap();
        handle
            .handoff_open(
                "HTTPS://Example.com/path".to_string(),
                Some("  Example  ".to_string()),
            )
            .await
            .unwrap();
        assert!(handle.find_phone(true, Some(120)).await.unwrap());
        handle
            .phone_media_control("play_pause".to_string())
            .await
            .unwrap();

        // Large reply (> MAX_PAYLOAD_SIZE) exercises multi-frame chunking
        let long_reply = "r".repeat(MAX_PAYLOAD_SIZE + 500);
        handle
            .reply_notification("k-big".to_string(), long_reply.clone())
            .await
            .unwrap();

        let frames = collect_reassembled_frames(&mut high_rx);
        assert_eq!(frames.len(), 7);

        assert_eq!(frames[0].1, CONT_NOTIF_DISMISS);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[0].2).unwrap(),
            json!({"key": "k-1"})
        );

        assert_eq!(frames[1].1, CONT_NOTIF_REPLY);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[1].2).unwrap(),
            json!({"key": "k-2", "text": "On my way"})
        );

        assert_eq!(frames[2].1, CONT_NOTIF_ACTION);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[2].2).unwrap(),
            json!({"key": "k-3", "action_id": "mark_read"})
        );

        assert_eq!(frames[3].1, CONT_HANDOFF_TO_PHONE);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[3].2).unwrap(),
            json!({"url": "https://Example.com/path", "title": "Example"})
        );

        assert_eq!(frames[4].1, CONT_FIND_PHONE);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[4].2).unwrap(),
            json!({"active": true, "duration_secs": 60})
        );

        assert_eq!(frames[5].1, CONT_PHONE_MEDIA_CONTROL);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[5].2).unwrap(),
            json!({"action": "play_pause"})
        );

        assert_eq!(frames[6].1, CONT_NOTIF_REPLY);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frames[6].2).unwrap(),
            json!({"key": "k-big", "text": long_reply})
        );

        // Validate all 6 allowed media actions and reject invalid ones with invalid_params (-32602)
        for act in ["play_pause", "next", "prev", "volume_up", "volume_down", "mute"] {
            assert!(handle.phone_media_control(act.to_string()).await.is_ok());
        }
        for bad in ["", "stop", "play-pause", "rewind"] {
            let err = handle.phone_media_control(bad.to_string()).await.unwrap_err();
            assert_eq!(err.code, -32602, "expected invalid_params for '{bad}'");
        }

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[test]
    fn validate_handoff_url_enforces_scheme_and_safety_rules() {
        assert_eq!(
            validate_handoff_url("  HTTPS://example.com/a?b=1#c  ", false).unwrap(),
            "https://example.com/a?b=1#c"
        );
        assert_eq!(
            validate_handoff_url("http://127.0.0.1:8080/", false).unwrap(),
            "http://127.0.0.1:8080/"
        );
        assert_eq!(
            validate_handoff_url("http://[::1]:8080/", false).unwrap(),
            "http://[::1]:8080/"
        );
        assert_eq!(
            validate_handoff_url("MAILTO:user@example.com", false).unwrap(),
            "mailto:user@example.com"
        );

        // Mobile schemes allowed outbound (true) and rejected locally on Linux (false)
        assert!(validate_handoff_url("tel:+15551234", false).is_err());
        assert!(validate_handoff_url("geo:37.77,-122.41", false).is_err());
        assert_eq!(
            validate_handoff_url("TEL:+15551234", true).unwrap(),
            "tel:+15551234"
        );
        assert_eq!(
            validate_handoff_url("geo:37.77,-122.41", true).unwrap(),
            "geo:37.77,-122.41"
        );

        // Unsafe / malformed URLs rejected in both modes
        let too_long = format!("https://example.com/{}", "a".repeat(2040));
        for bad in [
            "",
            "   ",
            "-https://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.com/a",
            "https://example.com/hello world",
            "https://example.com/line\nbreak",
            "https://example.com/\x00",
            "https://",
            "https:///path",
            "https://:8080/path",
            "https://user@/path",
            "http:example.com",
            "mailto://evil.com",
            "tel://1234",
            "geo://0,0",
            too_long.as_str(),
        ] {
            assert!(
                validate_handoff_url(bad, false).is_err(),
                "expected local reject for {bad}"
            );
            assert!(
                validate_handoff_url(bad, true).is_err(),
                "expected outbound reject for {bad}"
            );
        }
    }

    #[derive(Default)]
    struct MockNotifDaemonState {
        next_id: u32,
        closed_calls: Vec<u32>,
        actions_history: Vec<Vec<String>>,
    }

    struct MockNotifDaemon {
        state: Arc<Mutex<MockNotifDaemonState>>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl MockNotifDaemon {
        #[allow(clippy::too_many_arguments)]
        async fn notify(
            &self,
            _app_name: String,
            replaces_id: u32,
            _app_icon: String,
            _summary: String,
            _body: String,
            actions: Vec<String>,
            _hints: HashMap<String, OwnedValue>,
            _expire_timeout: i32,
        ) -> u32 {
            let mut guard = self.state.lock().unwrap();
            guard.actions_history.push(actions);
            guard.next_id += 1;
            if replaces_id != 0 {
                replaces_id
            } else {
                guard.next_id
            }
        }

        async fn close_notification(&self, id: u32) {
            self.state.lock().unwrap().closed_calls.push(id);
        }

        #[zbus(signal)]
        async fn notification_closed(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            id: u32,
            reason: u32,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn action_invoked(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            id: u32,
            action_key: &str,
        ) -> zbus::Result<()>;
    }

    struct MockDBus;

    #[zbus::interface(name = "org.freedesktop.DBus")]
    impl MockDBus {
        async fn hello(&self) -> String {
            ":1.1".to_string()
        }

        async fn add_match(&self, _rule: String) {}

        async fn remove_match(&self, _rule: String) {}
    }

    #[tokio::test]
    async fn dbus_signals_only_dismiss_on_reason_2_and_handle_actions() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let guid = "fedcba9876543210fedcba9876543210";
        let state = Arc::new(Mutex::new(MockNotifDaemonState::default()));

        let server_fut = zbus::connection::Builder::authenticated_socket(server_sock, guid)
            .unwrap()
            .serve_at("/org/freedesktop/DBus", MockDBus)
            .unwrap()
            .serve_at(
                NOTIFY_DBUS_PATH,
                MockNotifDaemon {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build();
        let client_fut = zbus::connection::Builder::authenticated_socket(client_sock, guid)
            .unwrap()
            .build();
        let (server_conn, client_conn) = tokio::try_join!(server_fut, client_fut).unwrap();

        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker(
            ContinuityConfig::default(),
            events_tx,
            Some(client_conn),
            shutdown_rx,
        );

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 8);
        handle.set_connected(Some(sender)).await;
        let _sync = high_rx.recv().await.unwrap();

        let tx = handle.continuity_tx();
        for (idx, key) in ["k-timeout", "k-prog", "k-user", "k-action"].iter().enumerate() {
            let n = sample_notification(key, &format!("Title {idx}"), 1000 + idx as u64);
            let mut payload = vec![CONT_NOTIF_POSTED];
            payload.extend_from_slice(&serde_json::to_vec(&n).unwrap());
            tx.send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4010 + idx as u16,
                FLAG_START | FLAG_END,
                0,
                BytesMut::from(payload.as_slice()),
            ))
            .await
            .unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
                .await
                .unwrap()
                .unwrap();
        }

        let obj_ref = server_conn
            .object_server()
            .interface::<_, MockNotifDaemon>(NOTIFY_DBUS_PATH)
            .await
            .unwrap();
        let emitter = obj_ref.signal_emitter();

        // reason == 1 (timeout) & reason == 3 (programmatic close) MUST NOT send CONT_NOTIF_DISMISS
        MockNotifDaemon::notification_closed(emitter, 1, 1).await.unwrap();
        MockNotifDaemon::notification_closed(emitter, 2, 3).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(high_rx.try_recv().is_err());

        // ActionInvoked("0") on id=4 sends CONT_NOTIF_ACTION
        MockNotifDaemon::action_invoked(emitter, 4, "0").await.unwrap();
        let action_frame = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(action_frame.payload[0], CONT_NOTIF_ACTION);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&action_frame.payload[1..]).unwrap(),
            json!({"key": "k-action", "action_id": "0"})
        );

        // ActionInvoked("dismiss") on id=4 sends CONT_NOTIF_DISMISS and closes desktop id=4
        MockNotifDaemon::action_invoked(emitter, 4, "dismiss")
            .await
            .unwrap();
        let dismiss_action_frame = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dismiss_action_frame.payload[0], CONT_NOTIF_DISMISS);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&dismiss_action_frame.payload[1..]).unwrap(),
            json!({"key": "k-action"})
        );

        // reason == 2 (user dismissed) on id=3 sends CONT_NOTIF_DISMISS
        MockNotifDaemon::notification_closed(emitter, 3, 2).await.unwrap();
        let dismiss_frame = tokio::time::timeout(Duration::from_secs(1), high_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dismiss_frame.payload[0], CONT_NOTIF_DISMISS);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&dismiss_frame.payload[1..]).unwrap(),
            json!({"key": "k-user"})
        );

        // k-timeout and k-prog remain in list; k-user and k-action were removed
        let remaining = handle.list_notifications().await.unwrap();
        assert_eq!(
            remaining.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["k-prog", "k-timeout"]
        );

        // Sending a snapshot keeping only k-new closes stale mirrored desktop notifications cleanly
        // without sending CONT_NOTIF_DISMISS.
        let n_keep = sample_notification("k-keep", "Keep", 3000);
        let n_drop = sample_notification("k-drop", "Drop", 2500);
        let mut snap1 = vec![CONT_NOTIF_SNAPSHOT];
        snap1.extend_from_slice(&serde_json::to_vec(&json!({ "notifications": [n_keep, n_drop] })).unwrap());
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4020,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(snap1.as_slice()),
        ))
        .await
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();

        let mut snap2 = vec![CONT_NOTIF_SNAPSHOT];
        snap2.extend_from_slice(&serde_json::to_vec(&json!({ "notifications": [n_keep] })).unwrap());
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4021,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(snap2.as_slice()),
        ))
        .await
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !state.lock().unwrap().closed_calls.is_empty(),
            "expected stale desktop notifications to be closed via CloseNotification"
        );
        assert!(high_rx.try_recv().is_err());

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn handoff_from_phone_validates_url_and_broadcasts_event() {
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker(
            ContinuityConfig {
                notifications_enabled: false,
                auto_open_handoff_urls: false,
                sync_phone_media: false,
                ..ContinuityConfig::default()
            },
            events_tx,
            None,
            shutdown_rx,
        );

        let tx = handle.continuity_tx();

        // Disallowed/mobile-only schemes must be dropped without broadcasting
        for bad_url in ["file:///etc/passwd", "tel:+15551234", "-https://evil.com"] {
            let mut payload = vec![CONT_HANDOFF_FROM_PHONE];
            payload.extend_from_slice(
                &serde_json::to_vec(&json!({ "url": bad_url, "title": "Bad" })).unwrap(),
            );
            tx.send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4030,
                FLAG_START | FLAG_END,
                0,
                BytesMut::from(payload.as_slice()),
            ))
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(events_rx.try_recv().is_err());

        // Valid HTTPS URL broadcasts handoff.received with normalized scheme and opened=false
        let mut ok_payload = vec![CONT_HANDOFF_FROM_PHONE];
        ok_payload.extend_from_slice(
            &serde_json::to_vec(&json!({ "url": "HTTPS://example.com/docs", "title": "  Docs  " }))
                .unwrap(),
        );
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4031,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(ok_payload.as_slice()),
        ))
        .await
        .unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event, "handoff.received");
        assert_eq!(
            ev.data,
            json!({
                "url": "https://example.com/docs",
                "title": "Docs",
                "opened": false,
            })
        );

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[test]
    fn extract_otp_google_prefix() {
        assert_eq!(
            extract_otp_code("Google", "G-741852 is your Google verification code"),
            Some("741852".to_string())
        );
    }

    #[test]
    fn extract_otp_spanish_verification_code() {
        assert_eq!(
            extract_otp_code("Banco", "Tu código de verificación es 482910"),
            Some("482910".to_string())
        );
        assert_eq!(
            extract_otp_code("Banco", "Tu código de verificación es 482910."),
            Some("482910".to_string())
        );
    }

    #[test]
    fn extract_otp_separated_hyphen_and_space() {
        assert_eq!(
            extract_otp_code("Seguridad", "Código: 123-456"),
            Some("123456".to_string())
        );
        assert_eq!(
            extract_otp_code("Auth", "Your login code is 123 456."),
            Some("123456".to_string())
        );
    }

    #[test]
    fn extract_otp_four_digit_pin_and_eight_digit_passcode() {
        assert_eq!(
            extract_otp_code("Acceso", "PIN de acceso: 8492"),
            Some("8492".to_string())
        );
        assert_eq!(
            extract_otp_code("SSO", "One-time passcode 91827364"),
            Some("91827364".to_string())
        );
    }

    #[test]
    fn extract_otp_spanish_security_phrase() {
        assert_eq!(
            extract_otp_code(
                "Confirmación",
                "Tu clave de seguridad para confirmar es 654321"
            ),
            Some("654321".to_string())
        );
    }

    #[test]
    fn extract_otp_prioritizes_six_digits_over_other_lengths() {
        assert_eq!(
            extract_otp_code("2FA", "Token 73915 expires soon, backup code 654321"),
            Some("654321".to_string())
        );
    }

    #[test]
    fn extract_otp_year_exclusion_and_override() {
        assert_eq!(
            extract_otp_code("Security notice", "Verification policy © 2026"),
            None
        );
        assert_eq!(
            extract_otp_code("Security notice", "In 2026 your OTP is 482910"),
            Some("482910".to_string())
        );
        assert_eq!(
            extract_otp_code("Verify", "Use code #2025 to sign in"),
            Some("2025".to_string())
        );
        assert_eq!(
            extract_otp_code("Verify", "OTP: 2026"),
            Some("2026".to_string())
        );
    }

    #[test]
    fn extract_otp_rejects_currency_and_percent() {
        assert_eq!(
            extract_otp_code("Payment verification", "Order total $49.99 and $1234.56"),
            None
        );
        assert_eq!(
            extract_otp_code("Verify", "Fee €2025 or £482910 or 1000%"),
            None
        );
    }

    #[test]
    fn extract_otp_rejects_phones_and_urls() {
        assert_eq!(
            extract_otp_code("Verify", "Call security team +34 612345678"),
            None
        );
        assert_eq!(
            extract_otp_code("Verify", "Support +34 612 345 678 or 123-456-7890"),
            None
        );
        assert_eq!(
            extract_otp_code("Login link", "Verify at https://example.com/123456"),
            None
        );
        assert_eq!(
            extract_otp_code("Confirm", "Contact user123456@example.com or /987654"),
            None
        );
    }

    #[test]
    fn extract_otp_rejects_missing_or_partial_keywords() {
        assert_eq!(extract_otp_code("Calendario", "Reunión a las 1630"), None);
        assert_eq!(
            extract_otp_code("Shopping list", "Order number 482910 shipped"),
            None
        );
    }

    struct MockOtpCompositor {
        set_calls: Arc<Mutex<Vec<ClipboardPayload>>>,
    }

    impl CompositorBackend for MockOtpCompositor {
        fn name(&self) -> &'static str {
            "mock-otp"
        }

        fn watch_clipboard(&self) -> mpsc::Receiver<hyprland_client::ClipboardEvent> {
            let (_tx, rx) = mpsc::channel(1);
            rx
        }

        fn set_clipboard<'a>(
            &'a self,
            payload: ClipboardPayload,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>,
        > {
            Box::pin(async move {
                self.set_calls.lock().unwrap().push(payload);
                Ok(())
            })
        }

        fn inject_fallback_input(
            &self,
            _ev: core_protocol::InputFallbackEvent,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn otp_notification_auto_copies_suppresses_echo_dedups_and_adds_action() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let guid = "0123456789abcdef0123456789abcdef";
        let state = Arc::new(Mutex::new(MockNotifDaemonState::default()));

        let server_fut = zbus::connection::Builder::authenticated_socket(server_sock, guid)
            .unwrap()
            .serve_at("/org/freedesktop/DBus", MockDBus)
            .unwrap()
            .serve_at(
                NOTIFY_DBUS_PATH,
                MockNotifDaemon {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build();
        let client_fut = zbus::connection::Builder::authenticated_socket(client_sock, guid)
            .unwrap()
            .build();
        let (_server_conn, client_conn) = tokio::try_join!(server_fut, client_fut).unwrap();

        let set_calls = Arc::new(Mutex::new(Vec::new()));
        let compositor: Arc<dyn CompositorBackend> = Arc::new(MockOtpCompositor {
            set_calls: Arc::clone(&set_calls),
        });
        let echo_suppressor = Arc::new(EchoSuppressor::default());

        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker_with_clipboard(
            ContinuityConfig::default(),
            events_tx,
            Some(client_conn),
            Some(compositor),
            Some(Arc::clone(&echo_suppressor)),
            shutdown_rx,
        );

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 8);
        handle.set_connected(Some(sender)).await;
        let _sync = high_rx.recv().await.unwrap();

        let mut notif = sample_notification("otp-sms-1", "Banco", 1000);
        notif.text = "Tu código de verificación es 482910".to_string();
        let mut payload = vec![CONT_NOTIF_POSTED];
        payload.extend_from_slice(&serde_json::to_vec(&notif).unwrap());

        let tx = handle.continuity_tx();
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4040,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(payload.as_slice()),
        ))
        .await
        .unwrap();

        let ev1 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.event, "otp.detected");
        assert_eq!(
            ev1.data,
            json!({
                "key": "otp-sms-1",
                "app_name": "WhatsApp",
                "code": "482910",
                "auto_copied": true,
            })
        );
        assert_eq!(ev2.event, "notification.posted");

        // Clipboard received "482910" once and echo suppressor recorded its hash
        {
            let calls = set_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0],
                ClipboardPayload::Memory {
                    mime: "text/plain;charset=utf-8".to_string(),
                    data: b"482910".to_vec(),
                }
            );
        }
        let hash = compute_clipboard_echo_hash(true, 6, b"482910", &[]);
        assert!(echo_suppressor.should_suppress(&hash));

        // Desktop notification includes controid_copy_otp action
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.actions_history.len(), 1);
            assert!(
                guard.actions_history[0].contains(&"controid_copy_otp".to_string()),
                "expected controid_copy_otp action, got {:?}",
                guard.actions_history[0]
            );
        }

        // Duplicate notification with same (key, code) does NOT re-copy or re-emit otp.detected
        tx.send(Frame::new(
            CHANNEL_CONTINUITY,
            0x4041,
            FLAG_START | FLAG_END,
            0,
            BytesMut::from(payload.as_slice()),
        ))
        .await
        .unwrap();
        let ev3 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev3.event, "notification.posted");
        assert_eq!(set_calls.lock().unwrap().len(), 1);

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn otp_action_invoked_copies_without_forwarding_android_action() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let guid = "11223344556677889900aabbccddeeff";
        let state = Arc::new(Mutex::new(MockNotifDaemonState::default()));

        let server_fut = zbus::connection::Builder::authenticated_socket(server_sock, guid)
            .unwrap()
            .serve_at("/org/freedesktop/DBus", MockDBus)
            .unwrap()
            .serve_at(
                NOTIFY_DBUS_PATH,
                MockNotifDaemon {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build();
        let client_fut = zbus::connection::Builder::authenticated_socket(client_sock, guid)
            .unwrap()
            .build();
        let (server_conn, client_conn) = tokio::try_join!(server_fut, client_fut).unwrap();

        let set_calls = Arc::new(Mutex::new(Vec::new()));
        let compositor: Arc<dyn CompositorBackend> = Arc::new(MockOtpCompositor {
            set_calls: Arc::clone(&set_calls),
        });
        let echo_suppressor = Arc::new(EchoSuppressor::default());

        let cfg = ContinuityConfig {
            auto_copy_otp: false,
            ..ContinuityConfig::default()
        };
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (handle, task) = spawn_continuity_worker_with_clipboard(
            cfg,
            events_tx,
            Some(client_conn),
            Some(compositor),
            Some(Arc::clone(&echo_suppressor)),
            shutdown_rx,
        );

        let (sender, mut high_rx, _low_rx) = PrioritySender::channel(32, 8);
        handle.set_connected(Some(sender)).await;
        let _sync = high_rx.recv().await.unwrap();

        let mut notif = sample_notification("otp-google-1", "Google", 1000);
        notif.text = "G-741852 is your Google verification code".to_string();
        let mut payload = vec![CONT_NOTIF_POSTED];
        payload.extend_from_slice(&serde_json::to_vec(&notif).unwrap());

        handle
            .continuity_tx()
            .send(Frame::new(
                CHANNEL_CONTINUITY,
                0x4042,
                FLAG_START | FLAG_END,
                0,
                BytesMut::from(payload.as_slice()),
            ))
            .await
            .unwrap();

        let ev1 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let _ev2 = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.event, "otp.detected");
        assert_eq!(ev1.data["auto_copied"], json!(false));
        assert!(set_calls.lock().unwrap().is_empty());

        let obj_ref = server_conn
            .object_server()
            .interface::<_, MockNotifDaemon>(NOTIFY_DBUS_PATH)
            .await
            .unwrap();
        MockNotifDaemon::action_invoked(obj_ref.signal_emitter(), 1, "controid_copy_otp")
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let calls = set_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0],
                ClipboardPayload::Memory {
                    mime: "text/plain;charset=utf-8".to_string(),
                    data: b"741852".to_vec(),
                }
            );
        }
        let hash = compute_clipboard_echo_hash(true, 6, b"741852", &[]);
        assert!(echo_suppressor.should_suppress(&hash));

        // Must NOT send CONT_NOTIF_ACTION back to phone
        assert!(
            tokio::time::timeout(Duration::from_millis(80), high_rx.recv())
                .await
                .is_err()
        );

        let _ = shutdown_tx.send(true);
        task.await.unwrap();
    }
}

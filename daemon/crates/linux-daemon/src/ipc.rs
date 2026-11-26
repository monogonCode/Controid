use crate::state::{CommandError, DaemonCommand, DaemonTelemetry};
use core_protocol::{CODEC_H264, CODEC_H265, RemoteInputEvent};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};
use tracing::{debug, warn};

pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
pub const IPC_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: i32,
    pub message: String,
}

impl From<CommandError> for IpcError {
    fn from(value: CommandError) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub result: Option<serde_json::Value>,
    pub error: Option<IpcError>,
}

impl IpcResponse {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: i32, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(IpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEvent {
    pub event: String,
    pub data: serde_json::Value,
}

pub fn default_socket_path() -> PathBuf {
    let base = dirs::runtime_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("controid").join("daemon.sock")
}

pub fn bind_ipc_listener(socket_path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    if let Ok(_meta) = std::fs::symlink_metadata(socket_path) {
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("IPC socket already active at {}", socket_path.display()),
            ));
        }
        std::fs::remove_file(socket_path)?;
    }

    let listener = UnixListener::bind(socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

pub async fn start_ipc_server(
    socket_path: PathBuf,
    cmd_tx: mpsc::Sender<DaemonCommand>,
    telemetry_rx: watch::Receiver<DaemonTelemetry>,
    events_tx: broadcast::Sender<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<JoinHandle<()>> {
    let listener = bind_ipc_listener(&socket_path)?;

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;

                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }

                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let cmd_tx = cmd_tx.clone();
                            let telemetry_rx = telemetry_rx.clone();
                            let events_tx = events_tx.clone();
                            let shutdown = shutdown.clone();
                            tokio::spawn(async move {
                                if let Err(err) = handle_client(
                                    stream,
                                    cmd_tx,
                                    telemetry_rx,
                                    events_tx,
                                    shutdown,
                                )
                                .await
                                {
                                    debug!(error = %err, "IPC client session ended");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "IPC accept error");
                        }
                    }
                }
            }
        }

        let _ = std::fs::remove_file(&socket_path);
    });

    Ok(handle)
}

async fn handle_client(
    stream: UnixStream,
    cmd_tx: mpsc::Sender<DaemonCommand>,
    telemetry_rx: watch::Receiver<DaemonTelemetry>,
    events_tx: broadcast::Sender<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_IPC_LINE_BYTES));

    loop {
        let line = tokio::select! {
            biased;

            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
                continue;
            }

            next_line = framed.next() => match next_line {
                Some(Ok(line)) => line,
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    let resp = IpcResponse::err(
                        0,
                        -32600,
                        format!("IPC line exceeds max length of {MAX_IPC_LINE_BYTES} bytes"),
                    );
                    if let Ok(encoded) = serde_json::to_string(&resp) {
                        let _ = framed.send(encoded).await;
                    }
                    return Ok(());
                }
                Some(Err(LinesCodecError::Io(err))) => return Err(err),
                None => return Ok(()),
            }
        };

        if line.trim().is_empty() {
            continue;
        }

        let req: IpcRequest = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(err) => {
                let resp = IpcResponse::err(0, -32700, format!("invalid JSON request: {err}"));
                send_response(&mut framed, &resp).await?;
                continue;
            }
        };

        if req.method == "events.subscribe" {
            let ack = IpcResponse::ok(req.id, json!({ "subscribed": true }));
            send_response(&mut framed, &ack).await?;
            return run_event_subscriber(framed, events_tx, shutdown).await;
        }

        let resp = dispatch_request(req, &cmd_tx, &telemetry_rx, &mut shutdown).await;
        send_response(&mut framed, &resp).await?;
    }
}

async fn run_event_subscriber(
    mut framed: Framed<UnixStream, LinesCodec>,
    events_tx: broadcast::Sender<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut rx = events_tx.subscribe();

    loop {
        tokio::select! {
            biased;

            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
            }

            ev = rx.recv() => match ev {
                Ok(event) => {
                    let line = serde_json::to_string(&event)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    framed.send(line).await.map_err(lines_err_to_io)?;
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "telemetry subscriber lagged; skipping older events to bound memory");
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },

            incoming = framed.next() => match incoming {
                None | Some(Err(_)) => return Ok(()),
                Some(Ok(_)) => {}
            }
        }
    }
}

async fn dispatch_request(
    req: IpcRequest,
    cmd_tx: &mpsc::Sender<DaemonCommand>,
    telemetry_rx: &watch::Receiver<DaemonTelemetry>,
    shutdown: &mut watch::Receiver<bool>,
) -> IpcResponse {
    let id = req.id;

    match req.method.as_str() {
        "device.status" => {
            let snapshot = telemetry_rx.borrow().clone();
            match serde_json::to_value(snapshot) {
                Ok(val) => IpcResponse::ok(id, val),
                Err(err) => IpcResponse::err(id, 5000, format!("serialization error: {err}")),
            }
        }

        "hotspot.enable" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::EnableHotspot { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "hotspot.disable" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::DisableHotspot { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "clipboard.send" => {
            let mime = match req.params.get("mime") {
                None => "text/plain".to_string(),
                Some(v) => match v.as_str() {
                    Some(s) if !s.is_empty() => s.to_string(),
                    _ => {
                        return IpcResponse::err(id, -32602, "params.mime must be a non-empty string");
                    }
                },
            };
            let data = match req.params.get("data").and_then(|v| v.as_str()) {
                Some(s) => s.as_bytes().to_vec(),
                None => {
                    return IpcResponse::err(id, -32602, "params.data string is required");
                }
            };

            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::SendClipboard { mime, data, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "stream.start" => {
            let max_fps = match req.params.get("max_fps") {
                None => None,
                Some(v) => match v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                    Some(fps) if fps > 0 => Some(fps),
                    _ => return IpcResponse::err(id, -32602, "params.max_fps must be u16 > 0"),
                },
            };
            let bitrate_mbps = match req.params.get("bitrate_mbps") {
                None => None,
                Some(v) => match v.as_u64().and_then(|n| u8::try_from(n).ok()) {
                    Some(b) if b > 0 => Some(b),
                    _ => return IpcResponse::err(id, -32602, "params.bitrate_mbps must be u8 > 0"),
                },
            };
            let codec = match req.params.get("codec") {
                None => None,
                Some(v) => {
                    if let Some(s) = v.as_str() {
                        match s.to_ascii_lowercase().as_str() {
                            "h264" | "avc" | "video/avc" => Some(CODEC_H264),
                            "h265" | "hevc" | "video/hevc" => Some(CODEC_H265),
                            _ => return IpcResponse::err(id, -32602, "unsupported params.codec"),
                        }
                    } else if let Some(n) = v.as_u64().and_then(|n| u8::try_from(n).ok()) {
                        if n == CODEC_H264 || n == CODEC_H265 {
                            Some(n)
                        } else {
                            return IpcResponse::err(id, -32602, "unsupported numeric params.codec");
                        }
                    } else {
                        return IpcResponse::err(id, -32602, "invalid params.codec");
                    }
                }
            };

            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::StartStream {
                    max_fps,
                    bitrate_mbps,
                    codec,
                    reply,
                },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "stream.stop" => {
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::StopStream { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "connection.resume" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::ResumeConnection { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "connection.disconnect" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::Disconnect { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "config.get" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::GetConfig { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "config.set" => {
            let config = req.params.clone();
            send_value_command(
                id,
                cmd_tx,
                move |reply| DaemonCommand::SetConfig { config, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "pair.discover" => {
            let timeout_secs = match parse_timeout_secs(id, &req.params, 10, 60) {
                Ok(secs) => secs,
                Err(resp) => return resp,
            };

            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::DiscoverDevices {
                    timeout_secs,
                    reply,
                },
                Duration::from_secs(timeout_secs + 5),
                shutdown,
            )
            .await
        }

        "lan.discover" => {
            let timeout_secs = match parse_timeout_secs(id, &req.params, 3, 15) {
                Ok(secs) => secs,
                Err(resp) => return resp,
            };

            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::DiscoverLanDevices {
                    timeout_secs,
                    reply,
                },
                Duration::from_secs(timeout_secs + 3),
                shutdown,
            )
            .await
        }

        "files.mount" => {
            let mount_point = match req.params.get("mount_point") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    _ => {
                        return IpcResponse::err(
                            id,
                            -32602,
                            "params.mount_point must be a non-empty string",
                        );
                    }
                },
            };

            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::MountFiles { mount_point, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "files.unmount" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::UnmountFiles { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "files.status" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::FilesStatus { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "input.key" => {
            let keycode = if let Some(kc_val) = req.params.get("keycode") {
                match kc_val.as_u64().and_then(|n| u16::try_from(n).ok()) {
                    Some(kc) if kc > 0 => kc,
                    _ => {
                        return IpcResponse::err(id, -32602, "params.keycode must be u16 > 0");
                    }
                }
            } else if let Some(name_val) = req.params.get("key") {
                match name_val.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                    Some("back") => 4,
                    Some("home") => 3,
                    Some("recents") | Some("app_switch") | Some("overview") => 187,
                    Some("power") => 26,
                    _ => {
                        return IpcResponse::err(
                            id,
                            -32602,
                            "params.key must be one of: back, home, recents, power",
                        );
                    }
                }
            } else {
                return IpcResponse::err(id, -32602, "params.keycode or params.key is required");
            };

            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::SendRemoteKey { keycode, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "notifications.list" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::NotificationsList { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "notifications.dismiss" => {
            let key = match require_non_blank_str(id, &req.params, "key") {
                Ok(k) => k,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::NotificationsDismiss { key, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "notifications.reply" => {
            let key = match require_non_blank_str(id, &req.params, "key") {
                Ok(k) => k,
                Err(resp) => return resp,
            };
            let text = match require_non_blank_str(id, &req.params, "text") {
                Ok(t) => t,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::NotificationsReply { key, text, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "notifications.action" => {
            let key = match require_non_blank_str(id, &req.params, "key") {
                Ok(k) => k,
                Err(resp) => return resp,
            };
            let action_id = match require_non_blank_str(id, &req.params, "action_id") {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::NotificationsAction {
                    key,
                    action_id,
                    reply,
                },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "handoff.open" => {
            let url = match require_non_blank_str(id, &req.params, "url") {
                Ok(u) => u,
                Err(resp) => return resp,
            };
            let title = match req.params.get("title") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let trimmed = s.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    }
                    None => {
                        return IpcResponse::err(
                            id,
                            -32602,
                            "params.title must be a string or null",
                        );
                    }
                },
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::HandoffOpen { url, title, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "device.find_phone" => {
            let active = match req.params.get("active") {
                None => true,
                Some(v) => match v.as_bool() {
                    Some(b) => b,
                    None => {
                        return IpcResponse::err(id, -32602, "params.active must be a boolean");
                    }
                },
            };
            let duration_secs = match req.params.get("duration_secs") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                    Some(d) if d > 0 => Some(d),
                    _ => {
                        return IpcResponse::err(
                            id,
                            -32602,
                            "params.duration_secs must be u16 > 0",
                        );
                    }
                },
            };
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::FindPhone {
                    active,
                    duration_secs,
                    reply,
                },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "phone.media_status" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::PhoneMediaStatus { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "phone.media_control" => {
            let action = match require_non_blank_str(id, &req.params, "action") {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::PhoneMediaControl { action, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "file.send" => {
            let path = match require_non_blank_str(id, &req.params, "path") {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::SendFile { path, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "file.transfers" => {
            send_value_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::FileTransfers { reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "remote.input" => {
            let event = match parse_remote_input_params(id, &req.params) {
                Ok(ev) => ev,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::SendRemoteInput { event, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        "remote.type" => {
            let text = match require_non_empty_str(id, &req.params, "text") {
                Ok(t) => t,
                Err(resp) => return resp,
            };
            send_unit_command(
                id,
                cmd_tx,
                |reply| DaemonCommand::SendRemoteText { text, reply },
                IPC_COMMAND_TIMEOUT,
                shutdown,
            )
            .await
        }

        other => IpcResponse::err(id, -32601, format!("unknown method: {other}")),
    }
}

fn require_non_empty_str(
    id: u64,
    params: &serde_json::Value,
    field: &str,
) -> Result<String, IpcResponse> {
    match params.get(field).and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(IpcResponse::err(
            id,
            -32602,
            format!("params.{field} must be a non-empty string"),
        )),
    }
}

fn parse_required_u64_range(
    id: u64,
    params: &serde_json::Value,
    field: &str,
    min: u64,
    max: u64,
) -> Result<u64, IpcResponse> {
    match params.get(field).and_then(|v| v.as_u64()) {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(IpcResponse::err(
            id,
            -32602,
            format!("params.{field} must be an integer in {min}..={max}"),
        )),
    }
}

fn parse_optional_u64_range(
    id: u64,
    params: &serde_json::Value,
    field: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, IpcResponse> {
    match params.get(field) {
        None => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(IpcResponse::err(
                id,
                -32602,
                format!("params.{field} must be an integer in {min}..={max}"),
            )),
        },
    }
}

fn parse_optional_i64_range(
    id: u64,
    params: &serde_json::Value,
    field: &str,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, IpcResponse> {
    match params.get(field) {
        None => Ok(default),
        Some(v) => match v.as_i64() {
            Some(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(IpcResponse::err(
                id,
                -32602,
                format!("params.{field} must be an integer in {min}..={max}"),
            )),
        },
    }
}

fn parse_remote_input_params(
    id: u64,
    params: &serde_json::Value,
) -> Result<RemoteInputEvent, IpcResponse> {
    let kind = params
        .get("kind")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase());

    match kind.as_deref() {
        Some("pointer") => {
            let action = parse_required_u64_range(id, params, "action", 0, 3)? as u8;
            let buttons = parse_optional_u64_range(id, params, "buttons", 0, 0, 7)? as u8;
            let x_norm =
                parse_required_u64_range(id, params, "x_norm", 0, u16::MAX as u64)? as u16;
            let y_norm =
                parse_required_u64_range(id, params, "y_norm", 0, u16::MAX as u64)? as u16;
            let vscroll = parse_optional_i64_range(id, params, "vscroll", 0, -127, 127)? as i8;
            Ok(RemoteInputEvent::Pointer {
                action,
                buttons,
                x_norm,
                y_norm,
                vscroll,
            })
        }
        Some("key") => {
            let action = parse_required_u64_range(id, params, "action", 0, 1)? as u8;
            let keycode =
                parse_required_u64_range(id, params, "keycode", 0, u16::MAX as u64)? as u16;
            let metastate =
                parse_optional_u64_range(id, params, "metastate", 0, 0, u32::MAX as u64)? as u32;
            let repeat =
                parse_optional_u64_range(id, params, "repeat", 0, 0, u16::MAX as u64)? as u16;
            Ok(RemoteInputEvent::Key {
                action,
                keycode,
                metastate,
                repeat,
            })
        }
        Some("text") => {
            let text = require_non_empty_str(id, params, "text")?;
            if text.len() > 1024 {
                return Err(IpcResponse::err(
                    id,
                    -32602,
                    "params.text exceeds 1024 bytes for remote.input kind=text",
                ));
            }
            Ok(RemoteInputEvent::Text { text })
        }
        _ => Err(IpcResponse::err(
            id,
            -32602,
            "params.kind must be one of: pointer, key, text",
        )),
    }
}

fn require_non_blank_str(
    id: u64,
    params: &serde_json::Value,
    field: &str,
) -> Result<String, IpcResponse> {
    match params.get(field).and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(IpcResponse::err(
            id,
            -32602,
            format!("params.{field} must be a non-blank string"),
        )),
    }
}

fn parse_timeout_secs(
    id: u64,
    params: &serde_json::Value,
    default_secs: u64,
    max_secs: u64,
) -> Result<u64, IpcResponse> {
    match params.get("timeout_secs") {
        None => Ok(default_secs),
        Some(v) => match v.as_u64() {
            Some(s) if (1..=max_secs).contains(&s) => Ok(s),
            _ => Err(IpcResponse::err(
                id,
                -32602,
                format!("params.timeout_secs must be between 1 and {max_secs}"),
            )),
        },
    }
}

async fn send_value_command<F>(
    id: u64,
    cmd_tx: &mpsc::Sender<DaemonCommand>,
    make_cmd: F,
    timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> IpcResponse
where
    F: FnOnce(oneshot::Sender<Result<serde_json::Value, CommandError>>) -> DaemonCommand,
{
    let (reply_tx, reply_rx) = oneshot::channel();
    if cmd_tx.try_send(make_cmd(reply_tx)).is_err() {
        return IpcResponse::err(id, 5003, "daemon command queue busy or unavailable");
    }

    tokio::select! {
        biased;
        changed = shutdown.changed() => {
            let _ = changed;
            IpcResponse::err(id, 5002, "daemon shutting down")
        }
        res = tokio::time::timeout(timeout, reply_rx) => match res {
            Ok(Ok(Ok(val))) => IpcResponse::ok(id, val),
            Ok(Ok(Err(err))) => IpcResponse {
                id,
                result: None,
                error: Some(err.into()),
            },
            Ok(Err(_)) => IpcResponse::err(id, 5000, "daemon dropped command reply"),
            Err(_) => IpcResponse::err(id, 5004, "daemon command timed out"),
        }
    }
}

async fn send_unit_command<F>(
    id: u64,
    cmd_tx: &mpsc::Sender<DaemonCommand>,
    make_cmd: F,
    timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> IpcResponse
where
    F: FnOnce(oneshot::Sender<Result<(), CommandError>>) -> DaemonCommand,
{
    let (reply_tx, reply_rx) = oneshot::channel();
    if cmd_tx.try_send(make_cmd(reply_tx)).is_err() {
        return IpcResponse::err(id, 5003, "daemon command queue busy or unavailable");
    }

    tokio::select! {
        biased;
        changed = shutdown.changed() => {
            let _ = changed;
            IpcResponse::err(id, 5002, "daemon shutting down")
        }
        res = tokio::time::timeout(timeout, reply_rx) => match res {
            Ok(Ok(Ok(()))) => IpcResponse::ok(id, json!({ "ok": true })),
            Ok(Ok(Err(err))) => IpcResponse {
                id,
                result: None,
                error: Some(err.into()),
            },
            Ok(Err(_)) => IpcResponse::err(id, 5000, "daemon dropped command reply"),
            Err(_) => IpcResponse::err(id, 5004, "daemon command timed out"),
        }
    }
}

async fn send_response(
    framed: &mut Framed<UnixStream, LinesCodec>,
    resp: &IpcResponse,
) -> io::Result<()> {
    let encoded =
        serde_json::to_string(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    framed.send(encoded).await.map_err(lines_err_to_io)
}

fn lines_err_to_io(err: LinesCodecError) -> io::Error {
    match err {
        LinesCodecError::MaxLineLengthExceeded => {
            io::Error::new(io::ErrorKind::InvalidData, "IPC line exceeded 64 KB")
        }
        LinesCodecError::Io(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DaemonLinkState;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_sock_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("controid-ipc-{label}-{unique}"))
    }

    #[tokio::test]
    async fn socket_permissions_methods_and_concurrent_clients() {
        let dir = temp_sock_dir("methods");
        let sock_path = dir.join("controid").join("daemon.sock");

        let (cmd_tx, mut cmd_rx) = mpsc::channel(32);
        let initial = DaemonTelemetry {
            state: DaemonLinkState::Connected,
            battery: Some(85),
            charging: false,
            tethering: false,
            hid_connected: true,
            transport: "lan".to_string(),
            peer_ip: Some("192.168.1.45".to_string()),
            encrypted: true,
        };
        let (tel_tx, tel_rx) = watch::channel(initial);
        let (events_tx, _) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_handle =
            start_ipc_server(sock_path.clone(), cmd_tx, tel_rx, events_tx, shutdown_rx)
                .await
                .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
            let dir_mode = std::fs::metadata(sock_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(sock_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        // Mock command handler
        let cmd_task = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    DaemonCommand::EnableHotspot { reply } => {
                        let _ = reply.send(Ok(json!({"status": "starting"})));
                    }
                    DaemonCommand::DisableHotspot { reply } => {
                        let _ = reply.send(Ok(json!({"status": "idle"})));
                    }
                    DaemonCommand::SendClipboard { reply, .. } => {
                        let _ = reply.send(Err(CommandError::not_connected()));
                    }
                    DaemonCommand::StartStream {
                        max_fps,
                        bitrate_mbps,
                        reply,
                        ..
                    } => {
                        let _ = reply.send(Ok(json!({
                            "active": true,
                            "max_fps": max_fps.unwrap_or(60),
                            "bitrate_mbps": bitrate_mbps.unwrap_or(8),
                        })));
                    }
                    DaemonCommand::StopStream { reply } => {
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::ResumeConnection { reply } => {
                        let _ = reply.send(Ok(json!({"status": "resuming"})));
                    }
                    DaemonCommand::Disconnect { reply } => {
                        let _ = reply.send(Ok(json!({"status": "idle"})));
                    }
                    DaemonCommand::GetConfig { reply } => {
                        let _ = reply.send(Ok(json!({
                            "network": {
                                "connection_mode": "auto",
                                "require_encryption": true
                            },
                            "continuity": {
                                "notifications_enabled": true,
                                "auto_open_handoff_urls": true,
                                "sync_phone_media": true,
                                "downloads_dir": "~/Downloads/Controid"
                            }
                        })));
                    }
                    DaemonCommand::SetConfig { config, reply } => {
                        let _ = reply.send(Ok(json!({"ok": true, "config": config})));
                    }
                    DaemonCommand::DiscoverDevices { timeout_secs, reply } => {
                        let _ = reply.send(Ok(json!({"timeout_secs": timeout_secs, "devices": []})));
                    }
                    DaemonCommand::DiscoverLanDevices { timeout_secs, reply } => {
                        let _ = reply.send(Ok(json!({
                            "timeout_secs": timeout_secs,
                            "devices": [{"name": "Android", "ip": "192.168.1.45", "port": 55777, "paired": true}],
                        })));
                    }
                    DaemonCommand::MountFiles { mount_point, reply } => {
                        let _ = reply.send(Ok(json!({
                            "mounted": true,
                            "mount_point": mount_point.unwrap_or_else(|| "/tmp/Controid".to_string()),
                            "connected": true,
                            "error": null
                        })));
                    }
                    DaemonCommand::UnmountFiles { reply } => {
                        let _ = reply.send(Ok(json!({
                            "mounted": false,
                            "mount_point": "/tmp/Controid",
                            "connected": true,
                            "error": null
                        })));
                    }
                    DaemonCommand::FilesStatus { reply } => {
                        let _ = reply.send(Ok(json!({
                            "mounted": false,
                            "mount_point": "/tmp/Controid",
                            "connected": true,
                            "error": null
                        })));
                    }
                    DaemonCommand::SendRemoteKey { keycode, reply } => {
                        assert!(keycode > 0);
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::NotificationsList { reply } => {
                        let _ = reply.send(Ok(json!({
                            "notifications": [{
                                "key": "0|com.example|1|null|1000",
                                "package": "com.example",
                                "app_name": "Messages",
                                "title": "Alex",
                                "text": "Hello!",
                                "sub_text": null,
                                "timestamp_ms": 1732380000000u64,
                                "clearable": true,
                                "can_reply": true,
                                "reply_label": "Reply",
                                "actions": [{"id": "mark_read", "label": "Mark read"}]
                            }]
                        })));
                    }
                    DaemonCommand::NotificationsDismiss { key, reply } => {
                        assert!(!key.trim().is_empty());
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::NotificationsReply { key, text, reply } => {
                        assert!(!key.trim().is_empty());
                        assert!(!text.trim().is_empty());
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::NotificationsAction {
                        key,
                        action_id,
                        reply,
                    } => {
                        assert!(!key.trim().is_empty());
                        assert!(!action_id.trim().is_empty());
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::HandoffOpen { url, reply, .. } => {
                        assert!(!url.trim().is_empty());
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::FindPhone {
                        active,
                        duration_secs,
                        reply,
                    } => {
                        let _ = duration_secs;
                        let _ = reply.send(Ok(json!({ "active": active })));
                    }
                    DaemonCommand::PhoneMediaStatus { reply } => {
                        let _ = reply.send(Ok(json!({
                            "playing": true,
                            "title": "Track",
                            "artist": "Artist",
                            "album": "Album",
                            "app": "Spotify",
                            "volume_pct": 65,
                            "muted": false
                        })));
                    }
                    DaemonCommand::PhoneMediaControl { action, reply } => {
                        assert!(!action.trim().is_empty());
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::SendFile { path, reply } => {
                        assert!(!path.trim().is_empty());
                        let _ = reply.send(Ok(json!({
                            "transfer_id": "tx-1",
                            "name": "photo.jpg",
                            "size": 12345
                        })));
                    }
                    DaemonCommand::FileTransfers { reply } => {
                        let _ = reply.send(Ok(json!({
                            "transfers": [{
                                "id": "tx-1",
                                "direction": "outbound",
                                "name": "photo.jpg",
                                "mime": "image/jpeg",
                                "size": 12345,
                                "transferred": 12345,
                                "state": "completed",
                                "path": "/tmp/photo.jpg",
                                "error": null
                            }]
                        })));
                    }
                    DaemonCommand::SendRemoteInput { event, reply } => {
                        let _ = event;
                        let _ = reply.send(Ok(()));
                    }
                    DaemonCommand::SendRemoteText { text, reply } => {
                        assert!(!text.is_empty());
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });

        let c1 = UnixStream::connect(&sock_path).await.unwrap();
        let c2 = UnixStream::connect(&sock_path).await.unwrap();
        let mut f1 = Framed::new(c1, LinesCodec::new_with_max_length(MAX_IPC_LINE_BYTES));
        let mut f2 = Framed::new(c2, LinesCodec::new_with_max_length(MAX_IPC_LINE_BYTES));

        f1.send(r#"{"id":3,"method":"device.status","params":{}}"#.to_string())
            .await
            .unwrap();
        f2.send(r#"{"id":1,"method":"hotspot.enable","params":{}}"#.to_string())
            .await
            .unwrap();

        let r1: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1.id, 3);
        assert_eq!(r1.result.as_ref().unwrap()["battery"], 85);
        assert_eq!(r1.result.as_ref().unwrap()["transport"], "lan");
        assert_eq!(r1.result.as_ref().unwrap()["peer_ip"], "192.168.1.45");
        assert_eq!(r1.result.as_ref().unwrap()["encrypted"], true);

        tel_tx.send_modify(|t| t.encrypted = false);
        f1.send(r#"{"id":30,"method":"device.status","params":{}}"#.to_string())
            .await
            .unwrap();
        let r_unenc: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(r_unenc.id, 30);
        assert_eq!(r_unenc.result.as_ref().unwrap()["encrypted"], false);

        let r2: IpcResponse =
            serde_json::from_str(&f2.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2.id, 1);
        assert_eq!(r2.result.as_ref().unwrap()["status"], "starting");

        f1.send(
            r#"{"id":4,"method":"clipboard.send","params":{"mime":"text/plain","data":"Hello"}}"#
                .to_string(),
        )
        .await
        .unwrap();
        let r4: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(r4.error.as_ref().unwrap().code, 5001);

        for req in [
            r#"{"id":5,"method":"stream.start","params":{"max_fps":60,"bitrate_mbps":8}}"#,
            r#"{"id":6,"method":"stream.stop","params":{}}"#,
            r#"{"id":7,"method":"connection.resume","params":{}}"#,
            r#"{"id":8,"method":"pair.discover","params":{"timeout_secs":5}}"#,
            r#"{"id":9,"method":"hotspot.disable","params":{}}"#,
            r#"{"id":10,"method":"config.get","params":{}}"#,
            r#"{"id":11,"method":"config.set","params":{"network":{"connection_mode":"lan","require_encryption":false},"continuity":{"notifications_enabled":false,"auto_open_handoff_urls":false,"sync_phone_media":false,"downloads_dir":"/tmp/controid-drops"}}}"#,
            r#"{"id":12,"method":"connection.disconnect","params":{}}"#,
            r#"{"id":13,"method":"files.mount","params":{}}"#,
            r#"{"id":14,"method":"files.status","params":{}}"#,
            r#"{"id":15,"method":"files.unmount","params":{}}"#,
            r#"{"id":16,"method":"input.key","params":{"key":"back"}}"#,
            r#"{"id":17,"method":"input.key","params":{"keycode":26}}"#,
            r#"{"id":18,"method":"lan.discover","params":{}}"#,
            r#"{"id":19,"method":"lan.discover","params":{"timeout_secs":5}}"#,
            r#"{"id":101,"method":"notifications.list","params":{}}"#,
            r#"{"id":102,"method":"notifications.dismiss","params":{"key":"k1"}}"#,
            r#"{"id":103,"method":"notifications.reply","params":{"key":"k1","text":"On my way"}}"#,
            r#"{"id":104,"method":"notifications.action","params":{"key":"k1","action_id":"mark_read"}}"#,
            r#"{"id":105,"method":"handoff.open","params":{"url":"https://example.com","title":null}}"#,
            r#"{"id":106,"method":"handoff.open","params":{"url":"https://example.com","title":"Example"}}"#,
            r#"{"id":107,"method":"device.find_phone","params":{}}"#,
            r#"{"id":108,"method":"device.find_phone","params":{"active":false,"duration_secs":15}}"#,
            r#"{"id":109,"method":"phone.media_status","params":{}}"#,
            r#"{"id":110,"method":"phone.media_control","params":{"action":"play_pause"}}"#,
            r#"{"id":1110,"method":"file.send","params":{"path":"/tmp/photo.jpg"}}"#,
            r#"{"id":1111,"method":"file.transfers","params":{}}"#,
            r#"{"id":1112,"method":"remote.input","params":{"kind":"pointer","action":1,"buttons":1,"x_norm":32768,"y_norm":32768,"vscroll":0}}"#,
            r#"{"id":1113,"method":"remote.input","params":{"kind":"pointer","action":3,"buttons":0,"x_norm":100,"y_norm":200,"vscroll":-127}}"#,
            r#"{"id":1114,"method":"remote.input","params":{"kind":"key","action":0,"keycode":66,"metastate":0,"repeat":0}}"#,
            r#"{"id":1115,"method":"remote.input","params":{"kind":"text","text":"a"}}"#,
            r#"{"id":1116,"method":"remote.type","params":{"text":"Hello from PC"}}"#,
        ] {
            f1.send(req.to_string()).await.unwrap();
            let resp: IpcResponse =
                serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
            assert!(resp.error.is_none(), "unexpected error on {req}: {resp:?}");
        }

        // Verify config.get continuity defaults and device.find_phone / notifications.list / phone.media_status shapes
        f1.send(r#"{"id":111,"method":"config.get","params":{}}"#.to_string())
            .await
            .unwrap();
        let cfg_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(cfg_resp.result.as_ref().unwrap()["continuity"]["notifications_enabled"], true);
        assert_eq!(cfg_resp.result.as_ref().unwrap()["continuity"]["auto_open_handoff_urls"], true);
        assert_eq!(cfg_resp.result.as_ref().unwrap()["continuity"]["sync_phone_media"], true);
        assert_eq!(
            cfg_resp.result.as_ref().unwrap()["continuity"]["downloads_dir"],
            "~/Downloads/Controid"
        );

        f1.send(r#"{"id":1117,"method":"file.send","params":{"path":"/tmp/photo.jpg"}}"#.to_string())
            .await
            .unwrap();
        let file_send_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(file_send_resp.result.as_ref().unwrap()["transfer_id"], "tx-1");
        assert_eq!(file_send_resp.result.as_ref().unwrap()["name"], "photo.jpg");

        f1.send(r#"{"id":1118,"method":"file.transfers","params":{}}"#.to_string())
            .await
            .unwrap();
        let file_transfers_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            file_transfers_resp.result.as_ref().unwrap()["transfers"][0]["id"],
            "tx-1"
        );

        f1.send(r#"{"id":112,"method":"notifications.list","params":{}}"#.to_string())
            .await
            .unwrap();
        let notif_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(notif_resp.result.as_ref().unwrap()["notifications"][0]["app_name"], "Messages");

        f1.send(r#"{"id":113,"method":"phone.media_status","params":{}}"#.to_string())
            .await
            .unwrap();
        let media_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(media_resp.result.as_ref().unwrap()["playing"], true);
        assert_eq!(media_resp.result.as_ref().unwrap()["volume_pct"], 65);

        f1.send(r#"{"id":114,"method":"device.find_phone","params":{"active":true}}"#.to_string())
            .await
            .unwrap();
        let fp_resp: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(fp_resp.result.as_ref().unwrap()["active"], true);

        // Verify lan.discover response payload shape and default/explicit timeout_secs
        f1.send(r#"{"id":20,"method":"lan.discover","params":{}}"#.to_string())
            .await
            .unwrap();
        let lan_default: IpcResponse =
            serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(lan_default.result.as_ref().unwrap()["timeout_secs"], 3);
        assert_eq!(
            lan_default.result.as_ref().unwrap()["devices"][0]["ip"],
            "192.168.1.45"
        );
        assert_eq!(
            lan_default.result.as_ref().unwrap()["devices"][0]["name"],
            "Android"
        );

        // Verify lan.discover and Continuity parameter validation
        for bad_req in [
            r#"{"id":21,"method":"lan.discover","params":{"timeout_secs":0}}"#,
            r#"{"id":22,"method":"lan.discover","params":{"timeout_secs":16}}"#,
            r#"{"id":23,"method":"lan.discover","params":{"timeout_secs":"fast"}}"#,
            r#"{"id":24,"method":"lan.discover","params":{"timeout_secs":null}}"#,
            r#"{"id":25,"method":"lan.discover","params":{"timeout_secs":-1}}"#,
            r#"{"id":120,"method":"notifications.dismiss","params":{}}"#,
            r#"{"id":121,"method":"notifications.dismiss","params":{"key":"   "}}"#,
            r#"{"id":122,"method":"notifications.reply","params":{"key":"k1","text":"   "}}"#,
            r#"{"id":123,"method":"notifications.reply","params":{"key":"","text":"hi"}}"#,
            r#"{"id":124,"method":"notifications.action","params":{"key":"k1"}}"#,
            r#"{"id":125,"method":"notifications.action","params":{"key":"k1","action_id":""}}"#,
            r#"{"id":126,"method":"handoff.open","params":{"url":""}}"#,
            r#"{"id":127,"method":"handoff.open","params":{"url":"https://example.com","title":123}}"#,
            r#"{"id":128,"method":"device.find_phone","params":{"active":"yes"}}"#,
            r#"{"id":129,"method":"device.find_phone","params":{"duration_secs":0}}"#,
            r#"{"id":130,"method":"device.find_phone","params":{"duration_secs":70000}}"#,
            r#"{"id":131,"method":"phone.media_control","params":{}}"#,
            r#"{"id":132,"method":"phone.media_control","params":{"action":"  "}}"#,
            r#"{"id":133,"method":"file.send","params":{}}"#,
            r#"{"id":134,"method":"file.send","params":{"path":"   "}}"#,
            r#"{"id":135,"method":"remote.input","params":{}}"#,
            r#"{"id":136,"method":"remote.input","params":{"kind":"unknown"}}"#,
            r#"{"id":137,"method":"remote.input","params":{"kind":"pointer","action":4,"buttons":0,"x_norm":0,"y_norm":0,"vscroll":0}}"#,
            r#"{"id":138,"method":"remote.input","params":{"kind":"pointer","action":1,"buttons":8,"x_norm":0,"y_norm":0,"vscroll":0}}"#,
            r#"{"id":139,"method":"remote.input","params":{"kind":"pointer","action":1,"buttons":1,"x_norm":70000,"y_norm":0,"vscroll":0}}"#,
            r#"{"id":140,"method":"remote.input","params":{"kind":"pointer","action":3,"buttons":0,"x_norm":0,"y_norm":0,"vscroll":-128}}"#,
            r#"{"id":141,"method":"remote.input","params":{"kind":"pointer","action":3,"buttons":0,"x_norm":0,"y_norm":0,"vscroll":128}}"#,
            r#"{"id":142,"method":"remote.input","params":{"kind":"key","action":2,"keycode":66,"metastate":0,"repeat":0}}"#,
            r#"{"id":143,"method":"remote.input","params":{"kind":"key","action":0,"keycode":70000,"metastate":0,"repeat":0}}"#,
            r#"{"id":144,"method":"remote.input","params":{"kind":"text","text":""}}"#,
            r#"{"id":145,"method":"remote.type","params":{}}"#,
            r#"{"id":146,"method":"remote.type","params":{"text":""}}"#,
        ] {
            f1.send(bad_req.to_string()).await.unwrap();
            let resp: IpcResponse =
                serde_json::from_str(&f1.next().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                resp.error.as_ref().map(|e| e.code),
                Some(-32602),
                "expected invalid_params on {bad_req}: {resp:?}"
            );
        }

        let _ = shutdown_tx.send(true);
        server_handle.await.unwrap();
        cmd_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subscriber_handles_lagged_broadcast_without_oom_or_crash() {
        let dir = temp_sock_dir("lag");
        let sock_path = dir.join("daemon.sock");

        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (_tel_tx, tel_rx) = watch::channel(DaemonTelemetry::default());
        // Small ring capacity (4) to trigger RecvError::Lagged deterministically
        let (events_tx, _) = broadcast::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_handle = start_ipc_server(
            sock_path.clone(),
            cmd_tx,
            tel_rx,
            events_tx.clone(),
            shutdown_rx,
        )
        .await
        .unwrap();

        let client = UnixStream::connect(&sock_path).await.unwrap();
        let mut framed = Framed::new(client, LinesCodec::new_with_max_length(MAX_IPC_LINE_BYTES));
        framed
            .send(r#"{"id":9,"method":"events.subscribe","params":{}}"#.to_string())
            .await
            .unwrap();
        let ack: IpcResponse =
            serde_json::from_str(&framed.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(ack.id, 9);

        // Overflow broadcast buffer before subscriber reads
        for i in 0..20 {
            let _ = events_tx.send(IpcEvent {
                event: "link.state_changed".to_string(),
                data: json!({"seq": i}),
            });
        }

        // Subscriber should still receive latest surviving events cleanly after Lagged
        let ev: IpcEvent =
            serde_json::from_str(&framed.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(ev.event, "link.state_changed");
        assert!(ev.data["seq"].as_u64().unwrap() >= 16);

        let _ = shutdown_tx.send(true);
        server_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oversized_ipc_line_rejected_cleanly() {
        let dir = temp_sock_dir("oversized");
        let sock_path = dir.join("daemon.sock");

        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (_tel_tx, tel_rx) = watch::channel(DaemonTelemetry::default());
        let (events_tx, _) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_handle =
            start_ipc_server(sock_path.clone(), cmd_tx, tel_rx, events_tx, shutdown_rx)
                .await
                .unwrap();

        let client = UnixStream::connect(&sock_path).await.unwrap();
        let mut framed = Framed::new(client, LinesCodec::new_with_max_length(MAX_IPC_LINE_BYTES * 2));
        let giant = "x".repeat(MAX_IPC_LINE_BYTES + 128);
        framed.send(giant).await.unwrap();

        let resp: IpcResponse =
            serde_json::from_str(&framed.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp.error.unwrap().code, -32600);

        let _ = shutdown_tx.send(true);
        server_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_telemetry_includes_none_transport_and_null_peer_ip() {
        let val = serde_json::to_value(DaemonTelemetry::default()).unwrap();
        assert_eq!(val["transport"], "none");
        assert!(val["peer_ip"].is_null());
        assert_eq!(val["encrypted"], false);
    }
}

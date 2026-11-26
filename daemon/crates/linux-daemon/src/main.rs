use anyhow::{Context, Result, anyhow};
use bytes::{Bytes, BytesMut};
use core_protocol::{
    CHANNEL_REMOTE_INPUT, CODEC_H264, CODEC_H265, ControlMessage, EchoSuppressor, FLAG_URGENT,
    FlowController, Frame, INITIAL_WINDOW_CREDITS, IdentityKeyPair, InputFallbackEvent,
    ProtocolCodec, RemoteInputEvent,
};
use futures::StreamExt;
use hyprland_client::{
    ClipboardEvent, ClipboardPayload, CompositorBackend, HidWatchdog, LinuxDesktopBackend,
    MpvVideoSink,
};
use linux_daemon::ble;
use linux_daemon::clipboard_worker::{
    ClipboardWorker, MAX_SPOOL_BYTES, OutboundClipboardRequest, compute_payload_echo_hash,
    purge_stale_spool_files,
};
use linux_daemon::config::AppConfig;
use linux_daemon::continuity_worker::{self, ContinuityHandle};
use linux_daemon::discovery::{self, DiscoveredLanPeer, LanDiscoveryHandle};
use linux_daemon::dispatcher::{
    ChannelRouter, Dispatcher, HandshakeError, perform_l7_handshake,
};
use linux_daemon::dock_worker::DockWorker;
use linux_daemon::file_drop_worker::{self, FileDropHandle};
use linux_daemon::files::{self, FilesHandle, default_files_socket_path};
use linux_daemon::ipc::{IpcEvent, default_socket_path, start_ipc_server};
use linux_daemon::network;
use linux_daemon::notify;
use linux_daemon::power::{self, PowerEvent};
use linux_daemon::sender::{
    DEFAULT_HIGH_CHANNEL_CAPACITY, DEFAULT_LOW_CHANNEL_CAPACITY, PrioritySender,
    run_priority_emitter,
};
use linux_daemon::state::{CommandError, DaemonCommand, DaemonLinkState, DaemonTelemetry};
use rand::Rng;
use serde_json::json;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, Sleep};
use tokio_util::codec::Framed;
use tracing::{debug, info, warn};

const LAN_TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
const LAN_CONNECTION_REFUSED_RETRY_DELAY: Duration = Duration::from_millis(300);
const LAN_DISCOVERY_CACHE_MAX_AGE: Duration = Duration::from_secs(30);
const LAN_DISCOVERY_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const BLE_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const BLE_TRIGGER_TIMEOUT: Duration = Duration::from_secs(45);
const WIFI_CONNECT_TIMEOUT_SECS: u64 = 25;
const HOTSPOT_GATEWAY_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const HOTSPOT_TCP_ROUNDS: usize = 8;
const HOTSPOT_TCP_ROUND_DELAY: Duration = Duration::from_millis(600);
const HOTSPOT_TCP_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2500);
const HOTSPOT_CONNECT_CUTOFF: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_DEAD_TIMEOUT: Duration = Duration::from_secs(20);
const STREAM_ACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectTransport {
    Lan { host: String },
    Hotspot { ssid: String, gateway: String },
}

enum ConnectOutcome {
    Progress(DaemonLinkState),
    MacDiscovered { mac: String, paired: bool },
    Connected {
        framed: Box<Framed<TcpStream, ProtocolCodec>>,
        verified_peer_pubkey: Option<[u8; 32]>,
        encrypted: bool,
        transport: ConnectTransport,
        active_host: String,
    },
    Failed {
        message: String,
        tethering_code: Option<String>,
        no_retry: bool,
    },
}

enum MediaWorkerCmd {
    Start(u8),
    Stop,
}

struct PendingStreamStart {
    codec: u8,
    reply: oneshot::Sender<Result<serde_json::Value, CommandError>>,
    deadline: Instant,
}

struct ActiveSession {
    sender: PrioritySender,
    outbound_clip_flow: FlowController,
    outbound_file_drop_flow: FlowController,
    shutdown_tx: watch::Sender<bool>,
    ctrl_rx: Option<mpsc::Receiver<Frame>>,
    local_clip_tx: mpsc::Sender<ClipboardEvent>,
    manual_clip_tx: mpsc::Sender<OutboundClipboardRequest>,
    media_cmd_tx: mpsc::Sender<MediaWorkerCmd>,
    session_end_rx: mpsc::Receiver<anyhow::Result<()>>,
    last_ctrl_rx: Instant,
    pending_stream: Option<PendingStreamStart>,
    stream_active: bool,
    emitter_handle: JoinHandle<()>,
    dispatcher_handle: JoinHandle<()>,
    clipboard_handle: JoinHandle<()>,
    media_handle: JoinHandle<()>,
    input_handle: JoinHandle<()>,
    dock_handle: JoinHandle<()>,
}

impl ActiveSession {
    async fn teardown(mut self, send_stream_stop: bool) {
        if send_stream_stop && self.stream_active {
            let _ = self
                .sender
                .try_send_high(Frame::ctrl_urgent(ControlMessage::StreamStop.encode()));
        }
        if let Some(pending) = self.pending_stream.take() {
            let _ = pending
                .reply
                .send(Err(CommandError::new(5002, "session terminated")));
        }

        let _ = self.media_cmd_tx.try_send(MediaWorkerCmd::Stop);
        self.outbound_clip_flow.close();
        self.outbound_file_drop_flow.close();
        let _ = self.shutdown_tx.send(true);

        // Wait briefly for graceful worker teardown (closes mpv & removes incomplete spool files).
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = self.clipboard_handle.await;
            let _ = self.media_handle.await;
        })
        .await;

        self.emitter_handle.abort();
        self.dispatcher_handle.abort();
        self.input_handle.abort();
        self.dock_handle.abort();
    }
}

fn merge_json_value(dst: &mut serde_json::Value, patch: &serde_json::Value) {
    match (dst, patch) {
        (serde_json::Value::Object(dst_map), serde_json::Value::Object(patch_map)) => {
            for (k, v) in patch_map {
                match dst_map.get_mut(k) {
                    Some(existing) if existing.is_object() && v.is_object() => {
                        merge_json_value(existing, v);
                    }
                    Some(existing) => {
                        *existing = v.clone();
                    }
                    None => {
                        dst_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (dst_slot, patch_val) => *dst_slot = patch_val.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatteryAlert {
    Low { pct: u8 },
    Full { pct: u8 },
}

#[derive(Debug, Default)]
struct BatteryAlertTracker {
    low_notified: bool,
    full_notified: bool,
}

impl BatteryAlertTracker {
    fn reset(&mut self) {
        self.low_notified = false;
        self.full_notified = false;
    }

    fn evaluate(&mut self, battery_pct: u8, charging: bool) -> Option<BatteryAlert> {
        if battery_pct >= 20 {
            self.low_notified = false;
        }
        if battery_pct <= 95 {
            self.full_notified = false;
        }

        if !charging && battery_pct <= 15 {
            if !self.low_notified {
                self.low_notified = true;
                return Some(BatteryAlert::Low { pct: battery_pct });
            }
        } else if charging && battery_pct >= 100 && !self.full_notified {
            self.full_notified = true;
            return Some(BatteryAlert::Full { pct: battery_pct });
        }
        None
    }
}

struct DaemonRuntime {
    config: AppConfig,
    identity_key: Arc<IdentityKeyPair>,
    linux_pubkey_fp: String,
    system_dbus: zbus::Connection,
    session_dbus: Option<zbus::Connection>,
    compositor: Arc<dyn CompositorBackend>,
    echo_suppressor: Arc<EchoSuppressor>,
    files: FilesHandle,
    continuity: ContinuityHandle,
    file_drop: FileDropHandle,
    lan_discovery: LanDiscoveryHandle,
    lan_discovery_task: Option<JoinHandle<()>>,
    lan_discovery_shutdown_tx: watch::Sender<bool>,
    lan_event_tx: mpsc::Sender<DiscoveredLanPeer>,
    telemetry: DaemonTelemetry,
    telemetry_tx: watch::Sender<DaemonTelemetry>,
    events_tx: broadcast::Sender<IpcEvent>,
    bt_resume_tx: mpsc::Sender<()>,
    bt_monitor_handle: JoinHandle<()>,
    hid_rx: watch::Receiver<bool>,
    hid_watch_active: bool,
    connect_task: Option<JoinHandle<()>>,
    connect_rx: Option<mpsc::Receiver<ConnectOutcome>>,
    connect_force_hotspot: bool,
    user_disconnected: bool,
    active_ssid: Option<String>,
    active_session: Option<ActiveSession>,
    retry_count: u32,
    retry_sleep: Option<Pin<Box<Sleep>>>,
    was_active_before_suspend: bool,
    last_error: Option<String>,
    last_fatal_error_notified: Option<String>,
    battery_alerts: BatteryAlertTracker,
}

impl DaemonRuntime {
    fn reset_link_telemetry(&mut self) {
        self.telemetry.tethering = false;
        self.telemetry.transport = "none".to_string();
        self.telemetry.peer_ip = None;
        self.telemetry.encrypted = false;
        self.active_ssid = None;
    }

    fn set_state(&mut self, next: DaemonLinkState) {
        if self.telemetry.state == next {
            return;
        }
        info!(from = %self.telemetry.state, to = %next, "daemon link state transition");
        self.telemetry.state = next;
        if next != DaemonLinkState::Connected {
            self.reset_link_telemetry();
        } else {
            self.last_error = None;
            self.last_fatal_error_notified = None;
        }
        self.publish_telemetry();
        let _ = self.events_tx.send(IpcEvent {
            event: "link.state_changed".to_string(),
            data: json!({
                "state": next.as_str(),
                "ssid": self.active_ssid.as_deref().unwrap_or(&self.config.device.hotspot_ssid),
                "transport": self.telemetry.transport,
                "peer_ip": self.telemetry.peer_ip,
                "encrypted": self.telemetry.encrypted,
            }),
        });
    }

    fn publish_telemetry(&self) {
        let _ = self.telemetry_tx.send(self.telemetry.clone());
    }

    fn cancel_connect_and_backoff(&mut self) {
        if let Some(handle) = self.connect_task.take() {
            handle.abort();
        }
        self.connect_rx = None;
        self.connect_force_hotspot = false;
        self.retry_sleep = None;
    }

    fn start_connect_pipeline(&mut self, force_hotspot: bool, priority_lan_host: Option<String>) {
        if self.active_session.is_some() || self.connect_task.is_some() {
            return;
        }
        self.connect_force_hotspot = force_hotspot;
        self.retry_sleep = None;
        let mode = if force_hotspot {
            "hotspot"
        } else {
            self.config.network.normalized_connection_mode()
        };
        let initial_state = if !force_hotspot && mode != "hotspot" {
            DaemonLinkState::ConnectingWifi
        } else {
            DaemonLinkState::ConnectingBle
        };
        self.set_state(initial_state);

        let (tx, rx) = mpsc::channel(16);
        let config = self.config.clone();
        let system_dbus = self.system_dbus.clone();
        let identity_key = Arc::clone(&self.identity_key);
        let lan_discovery = self.lan_discovery.clone();
        let linux_pubkey_fp = self.linux_pubkey_fp.clone();

        let handle = tokio::spawn(async move {
            run_connect_pipeline(ConnectPipelineCtx {
                config,
                system_dbus,
                identity_key,
                lan_discovery,
                linux_pubkey_fp,
                force_hotspot,
                priority_lan_host,
                tx,
            })
            .await;
        });

        self.connect_task = Some(handle);
        self.connect_rx = Some(rx);
    }

    async fn enter_suspended(&mut self) {
        self.was_active_before_suspend = self.active_session.is_some()
            || self.connect_task.is_some()
            || self.retry_sleep.is_some();

        self.cancel_connect_and_backoff();
        self.retry_count = 0;
        if let Some(session) = self.active_session.take() {
            session.teardown(true).await;
        }
        self.files.set_connected(None).await;
        self.continuity.set_connected(None).await;
        self.file_drop.set_connected(None).await;
        self.battery_alerts.reset();
        self.reset_link_telemetry();
        self.set_state(DaemonLinkState::Suspended);
    }

    async fn handle_resumed(&mut self) {
        if self.telemetry.state != DaemonLinkState::Suspended {
            return;
        }
        self.set_state(DaemonLinkState::Idle);
        let should_resume = self.was_active_before_suspend
            || (!self.config.device.hotspot_ssid.trim().is_empty()
                && network::is_ssid_active(&self.system_dbus, &self.config.device.hotspot_ssid)
                    .await
                    .unwrap_or(false));
        self.was_active_before_suspend = false;
        if !self.user_disconnected {
            if self.config.network.auto_connect_lan
                && self.config.network.normalized_connection_mode() != "hotspot"
            {
                self.lan_discovery.trigger_probe();
            }
            if should_resume {
                self.retry_count = 0;
                self.start_connect_pipeline(false, None);
            }
        }
    }

    fn schedule_retry_or_exhaust(&mut self, err: &anyhow::Error) {
        let err_str = err.to_string();
        self.last_error = Some(err_str.clone());
        let max_retries = self.config.network.max_retries;
        self.retry_count = self.retry_count.saturating_add(1);

        if self.retry_count <= max_retries {
            let delay = compute_backoff_delay(self.retry_count);
            warn!(
                attempt = self.retry_count,
                max_retries,
                delay_ms = delay.as_millis() as u64,
                error = %err_str,
                "connection attempt failed; scheduling exponential backoff retry"
            );
            self.set_state(DaemonLinkState::Idle);
            self.retry_sleep = Some(Box::pin(tokio::time::sleep(delay)));
        } else {
            warn!(
                max_retries,
                error = %err_str,
                "connection retries exhausted; entering passive Idle"
            );
            self.retry_count = 0;
            self.retry_sleep = None;
            self.connect_force_hotspot = false;
            self.set_state(DaemonLinkState::Idle);
            if self.last_fatal_error_notified.as_deref() != Some(err_str.as_str()) {
                self.last_fatal_error_notified = Some(err_str.clone());
                if let Some(ref session_dbus) = self.session_dbus {
                    notify::notify_fire_and_forget(
                        session_dbus.clone(),
                        "Controid Connection Failed",
                        &format!("Unable to connect after {max_retries} retries: {err_str}"),
                        2,
                    );
                }
            } else {
                warn!(error = %err_str, "suppressing duplicate fatal desktop error notification");
            }
        }
    }

    fn update_discovered_mac(&mut self, mac: String, paired: bool) {
        if mac.is_empty() || self.config.device.mac_address.eq_ignore_ascii_case(&mac) {
            return;
        }
        if !paired && !self.config.device.mac_address.trim().is_empty() {
            info!(
                discovered_mac = %mac,
                configured_mac = %self.config.device.mac_address,
                "preserving configured Bluetooth MAC instead of unpaired RPA"
            );
            return;
        }
        info!(mac = %mac, paired, "updating persisted Controid Bluetooth MAC");
        self.config.device.mac_address = mac.clone();
        if let Err(err) = self.config.save() {
            warn!(error = %err, "failed to save updated MAC to config.toml");
        }

        self.bt_monitor_handle.abort();
        self.bt_monitor_handle = ble::spawn_bt_reconnect_monitor(
            self.system_dbus.clone(),
            mac.clone(),
            self.config.network.reconnect_cooldown_secs,
            self.bt_resume_tx.clone(),
        );
        self.hid_rx = HidWatchdog::spawn(Some(mac));
        self.hid_watch_active = true;
        self.telemetry.hid_connected = *self.hid_rx.borrow_and_update();
        self.publish_telemetry();
    }

    async fn install_active_session(
        &mut self,
        framed: Framed<TcpStream, ProtocolCodec>,
        verified_peer_pubkey: Option<[u8; 32]>,
        encrypted: bool,
        transport: ConnectTransport,
        active_host: String,
    ) {
        let mut config_updated = false;
        if let Some(pubkey) = verified_peer_pubkey
            && self.config.device.peer_ed25519_pubkey_hex.is_none()
        {
            self.config.set_peer_pubkey(&pubkey);
            config_updated = true;
        }
        if let ConnectTransport::Lan { ref host } = transport
            && self.config.network.direct_host != *host
        {
            self.config.network.direct_host = host.clone();
            config_updated = true;
        }
        if config_updated {
            if let Err(err) = self.config.save() {
                warn!(error = %err, "failed to persist updated config after connect");
            } else if let Ok(snapshot) = self.config_snapshot_json() {
                let _ = self.events_tx.send(IpcEvent {
                    event: "config.changed".to_string(),
                    data: snapshot,
                });
            }
        }

        self.retry_count = 0;
        self.retry_sleep = None;

        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (sink, stream) = framed.split();
        let (sender, high_rx, low_rx) = PrioritySender::channel(
            DEFAULT_HIGH_CHANNEL_CAPACITY,
            DEFAULT_LOW_CHANNEL_CAPACITY,
        );
        let outbound_clip_flow = FlowController::new(INITIAL_WINDOW_CREDITS);
        let outbound_file_drop_flow = FlowController::new(INITIAL_WINDOW_CREDITS);

        let (ctrl_tx, ctrl_rx) = mpsc::channel(64);
        let (clip_meta_tx, clip_meta_rx) = mpsc::channel(32);
        let (clip_data_tx, clip_data_rx) = mpsc::channel(64);
        let (media_tx, media_rx) = mpsc::channel(128);
        let (input_tx, input_rx) = mpsc::channel(64);
        let (dock_tx, dock_rx) = mpsc::channel(32);

        let (local_clip_tx, local_clip_rx) = mpsc::channel(16);
        let (manual_clip_tx, manual_clip_rx) = mpsc::channel(16);
        let (media_cmd_tx, media_cmd_rx) = mpsc::channel(8);
        let (session_end_tx, session_end_rx) = mpsc::channel(4);

        let router = ChannelRouter {
            ctrl_tx,
            clip_meta_tx,
            clip_data_tx,
            media_tx,
            input_tx,
            files_tx: self.files.files_tx.clone(),
            dock_tx,
            continuity_tx: self.continuity.continuity_tx(),
            file_drop_tx: self.file_drop.file_drop_tx(),
        };

        let emitter_end_tx = session_end_tx.clone();
        let emitter_handle = tokio::spawn(async move {
            let res = run_priority_emitter(sink, high_rx, low_rx)
                .await
                .map_err(anyhow::Error::from);
            let _ = emitter_end_tx.try_send(res);
        });

        let media_needs_keyframe = Arc::new(AtomicBool::new(false));
        let dispatcher = Dispatcher::new(router, sender.clone())
            .with_outbound_clip_flow(outbound_clip_flow.clone())
            .with_outbound_file_drop_flow(outbound_file_drop_flow.clone())
            .with_media_keyframe_flag(Arc::clone(&media_needs_keyframe));
        let disp_shutdown = shutdown_rx.clone();
        let disp_end_tx = session_end_tx;
        let dispatcher_handle = tokio::spawn(async move {
            let res = dispatcher
                .run(stream, disp_shutdown)
                .await
                .map_err(anyhow::Error::from);
            let _ = disp_end_tx.try_send(res);
        });

        let echo_suppressor = Arc::clone(&self.echo_suppressor);
        let clipboard_worker = ClipboardWorker::new(
            session_id,
            sender.clone(),
            outbound_clip_flow.clone(),
            echo_suppressor,
            self.events_tx.clone(),
        )
        .with_compositor(Arc::clone(&self.compositor));
        let clip_shutdown = shutdown_rx.clone();
        let clipboard_handle = tokio::spawn(async move {
            clipboard_worker
                .run(
                    clip_meta_rx,
                    clip_data_rx,
                    local_clip_rx,
                    manual_clip_rx,
                    clip_shutdown,
                )
                .await;
        });

        let media_shutdown = shutdown_rx.clone();
        let media_events = self.events_tx.clone();
        let media_sender = sender.clone();
        let media_keyframe_flag = Arc::clone(&media_needs_keyframe);
        let media_handle = tokio::spawn(async move {
            run_media_worker(
                media_rx,
                media_cmd_rx,
                media_sender,
                media_events,
                media_keyframe_flag,
                media_shutdown,
            )
            .await;
        });

        let input_compositor = Arc::clone(&self.compositor);
        let input_hid_rx = self.hid_rx.clone();
        let input_shutdown = shutdown_rx.clone();
        let input_handle = tokio::spawn(async move {
            run_input_worker(input_rx, input_compositor, input_hid_rx, input_shutdown).await;
        });

        let dock_worker = DockWorker::new(sender.clone());
        let dock_shutdown = shutdown_rx;
        let dock_handle = tokio::spawn(async move {
            dock_worker.run(dock_rx, dock_shutdown).await;
        });

        self.active_session = Some(ActiveSession {
            sender,
            outbound_clip_flow,
            outbound_file_drop_flow: outbound_file_drop_flow.clone(),
            shutdown_tx,
            ctrl_rx: Some(ctrl_rx),
            local_clip_tx,
            manual_clip_tx,
            media_cmd_tx,
            session_end_rx,
            last_ctrl_rx: Instant::now(),
            pending_stream: None,
            stream_active: false,
            emitter_handle,
            dispatcher_handle,
            clipboard_handle,
            media_handle,
            input_handle,
            dock_handle,
        });

        match &transport {
            ConnectTransport::Lan { .. } => {
                self.telemetry.tethering = false;
                self.telemetry.transport = "lan".to_string();
                self.active_ssid = Some(String::new());
            }
            ConnectTransport::Hotspot { ssid, .. } => {
                self.telemetry.tethering = true;
                self.telemetry.transport = "hotspot".to_string();
                self.active_ssid = Some(ssid.clone());
            }
        }
        self.telemetry.peer_ip = Some(active_host);
        self.telemetry.encrypted = encrypted;
        self.set_state(DaemonLinkState::Connected);
        let session_sender = self.active_session.as_ref().unwrap().sender.clone();
        self.files.set_connected(Some(session_sender.clone())).await;
        self.continuity.set_connected(Some(session_sender.clone())).await;
        self.file_drop
            .set_connected(Some((session_sender, outbound_file_drop_flow)))
            .await;
        if self.config.files.auto_mount {
            let files = self.files.clone();
            let mount_point = Some(self.config.files.mount_point.clone());
            tokio::spawn(async move {
                if let Err(err) = files.mount(mount_point).await {
                    warn!(error = %err.message, "auto-mount failed on connect");
                }
            });
        }

        if !*self.hid_rx.borrow() && !self.config.device.mac_address.trim().is_empty() {
            let dbus = self.system_dbus.clone();
            let mac = self.config.device.mac_address.clone();
            tokio::spawn(async move {
                ble::ensure_hid_profile_connected(&dbus, &mac).await;
            });
        }
    }

    fn config_snapshot_json(&self) -> Result<serde_json::Value> {
        let mut val = serde_json::to_value(&self.config)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "config_path".to_string(),
                json!(AppConfig::config_path().display().to_string()),
            );
            obj.insert("last_error".to_string(), json!(self.last_error));
        }
        Ok(val)
    }

    async fn handle_command(&mut self, cmd: DaemonCommand) {
        match cmd {
            DaemonCommand::EnableHotspot { reply } => {
                self.user_disconnected = false;
                if self.telemetry.state == DaemonLinkState::Connected && self.telemetry.tethering {
                    let _ = reply.send(Ok(json!({ "status": "connected", "tethering": true })));
                    return;
                }
                if self.connect_task.is_some() && self.connect_force_hotspot {
                    let _ = reply.send(Ok(json!({ "status": "starting" })));
                    return;
                }
                if self.config.device.hotspot_ssid.trim().is_empty()
                    && self.config.device.mac_address.trim().is_empty()
                {
                    let _ = reply.send(Err(CommandError::new(
                        4001,
                        "device.hotspot_ssid and device.mac_address are empty; pair or configure the phone hotspot SSID first",
                    )));
                    return;
                }
                if let Some(session) = self.active_session.take() {
                    session.teardown(false).await;
                }
                self.files.set_connected(None).await;
                self.continuity.set_connected(None).await;
                self.file_drop.set_connected(None).await;
                self.battery_alerts.reset();
                self.cancel_connect_and_backoff();
                self.reset_link_telemetry();
                self.set_state(DaemonLinkState::Idle);
                self.retry_count = 0;
                self.last_error = None;
                self.last_fatal_error_notified = None;
                self.start_connect_pipeline(true, None);
                let _ = reply.send(Ok(json!({ "status": "starting" })));
            }

            DaemonCommand::DisableHotspot { reply } => {
                self.user_disconnected = true;
                self.cancel_connect_and_backoff();
                self.retry_count = 0;
                self.last_error = None;
                self.last_fatal_error_notified = None;
                if let Some(session) = self.active_session.take() {
                    session.teardown(true).await;
                }
                self.files.set_connected(None).await;
                self.continuity.set_connected(None).await;
                self.file_drop.set_connected(None).await;
                self.battery_alerts.reset();
                self.reset_link_telemetry();
                self.set_state(DaemonLinkState::Idle);
                self.publish_telemetry();

                if !self.config.device.mac_address.trim().is_empty() {
                    let dbus = self.system_dbus.clone();
                    let mac = self.config.device.mac_address.clone();
                    let uuid = self.config.device.service_uuid.clone();
                    let key = Arc::clone(&self.identity_key);
                    tokio::spawn(async move {
                        if let Err(err) = ble::stop_hotspot(&dbus, &mac, &uuid, &key).await {
                            debug!(error = %err, "best-effort stop_hotspot finished");
                        }
                    });
                }

                let _ = reply.send(Ok(json!({ "status": "idle" })));
            }

            DaemonCommand::ResumeConnection { reply } => {
                self.user_disconnected = false;
                if self.telemetry.state == DaemonLinkState::Connected {
                    let _ = reply.send(Ok(json!({ "status": "connected" })));
                    return;
                }
                if self.connect_task.is_some() {
                    let _ = reply.send(Ok(json!({ "status": "starting" })));
                    return;
                }
                self.retry_count = 0;
                self.last_error = None;
                self.last_fatal_error_notified = None;
                self.start_connect_pipeline(false, None);
                let _ = reply.send(Ok(json!({ "status": "resuming" })));
            }

            DaemonCommand::Disconnect { reply } => {
                self.user_disconnected = true;
                self.cancel_connect_and_backoff();
                self.retry_count = 0;
                self.last_error = None;
                self.last_fatal_error_notified = None;
                if let Some(session) = self.active_session.take() {
                    session.teardown(true).await;
                }
                self.files.set_connected(None).await;
                self.continuity.set_connected(None).await;
                self.file_drop.set_connected(None).await;
                self.battery_alerts.reset();
                self.reset_link_telemetry();
                self.set_state(DaemonLinkState::Idle);
                self.publish_telemetry();
                let _ = reply.send(Ok(json!({ "status": "idle" })));
            }

            DaemonCommand::GetConfig { reply } => match self.config_snapshot_json() {
                Ok(val) => {
                    let _ = reply.send(Ok(val));
                }
                Err(err) => {
                    let _ = reply.send(Err(CommandError::internal(err.to_string())));
                }
            },

            DaemonCommand::SetConfig { config, reply } => {
                if !config.is_object() {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "config.set params must be a JSON object",
                    )));
                    return;
                }

                let mut base = match serde_json::to_value(&self.config) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::internal(err.to_string())));
                        return;
                    }
                };
                merge_json_value(&mut base, &config);

                let mut updated: AppConfig = match serde_json::from_value(base) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::invalid_params(format!(
                            "invalid config fields: {err}"
                        ))));
                        return;
                    }
                };

                updated.device.mac_address = updated.device.mac_address.trim().to_ascii_uppercase();
                updated.device.hotspot_ssid = updated.device.hotspot_ssid.trim().to_string();
                updated.device.service_uuid = updated.device.service_uuid.trim().to_string();
                if updated.device.service_uuid.is_empty() {
                    updated.device.service_uuid = ble::SERVICE_UUID.to_string();
                }
                if updated
                    .device
                    .peer_ed25519_pubkey_hex
                    .as_deref()
                    .is_some_and(|s| s.trim().is_empty())
                {
                    updated.device.peer_ed25519_pubkey_hex = None;
                }
                if let Err(err) = updated.peer_pubkey_bytes() {
                    let _ = reply.send(Err(CommandError::invalid_params(err.to_string())));
                    return;
                }
                if updated.network.tcp_port == 0 {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "network.tcp_port must be > 0",
                    )));
                    return;
                }
                if updated.network.discovery_port == 0 {
                    updated.network.discovery_port = discovery::DEFAULT_DISCOVERY_PORT;
                }
                updated.network.gateway_ip = updated.network.gateway_ip.trim().to_string();
                if updated.network.gateway_ip.is_empty() {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "network.gateway_ip cannot be empty",
                    )));
                    return;
                }
                updated.network.direct_host = updated.network.direct_host.trim().to_string();
                updated.network.connection_mode =
                    updated.network.normalized_connection_mode().to_string();
                if updated.streaming.max_fps == 0 || updated.streaming.bitrate_mbps == 0 {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "streaming.max_fps and bitrate_mbps must be > 0",
                    )));
                    return;
                }
                updated.files.mount_point = updated.files.mount_point.trim().to_string();
                if updated.files.mount_point.is_empty() {
                    updated.files.mount_point = "~/Controid".to_string();
                }
                updated.continuity.downloads_dir =
                    updated.continuity.downloads_dir.trim().to_string();
                if updated.continuity.downloads_dir.is_empty() {
                    updated.continuity.downloads_dir = "~/Downloads/Controid".to_string();
                }

                if let Err(err) = updated.save() {
                    let _ = reply.send(Err(CommandError::internal(format!(
                        "failed to save config: {err}"
                    ))));
                    return;
                }

                let mac_changed =
                    !self.config.device.mac_address.eq_ignore_ascii_case(&updated.device.mac_address);
                let cooldown_changed = self.config.network.reconnect_cooldown_secs
                    != updated.network.reconnect_cooldown_secs;
                let mount_point_changed = self.config.files.mount_point != updated.files.mount_point;
                let continuity_changed = self.config.continuity != updated.continuity;
                let downloads_dir_changed =
                    self.config.continuity.downloads_dir != updated.continuity.downloads_dir;
                let discovery_changed = self.config.network.discovery_port
                    != updated.network.discovery_port
                    || self.config.network.tcp_port != updated.network.tcp_port;
                let old_discovery_port = self.config.network.discovery_port;
                let old_tcp_port = self.config.network.tcp_port;
                self.config = updated;

                if mount_point_changed {
                    self.files
                        .update_config(self.config.files.mount_point.clone())
                        .await;
                }
                if continuity_changed {
                    self.continuity
                        .update_config(self.config.continuity.clone())
                        .await;
                }
                if downloads_dir_changed {
                    self.file_drop
                        .update_downloads_dir(self.config.continuity.downloads_dir.clone())
                        .await;
                }

                if discovery_changed {
                    info!(
                        old_discovery_port,
                        new_discovery_port = self.config.network.discovery_port,
                        old_tcp_port,
                        new_tcp_port = self.config.network.tcp_port,
                        "restarting LAN discovery service due to port change"
                    );
                    let _ = self.lan_discovery_shutdown_tx.send(true);
                    if let Some(mut old_task) = self.lan_discovery_task.take()
                        && tokio::time::timeout(Duration::from_millis(500), &mut old_task)
                            .await
                            .is_err()
                    {
                        old_task.abort();
                    }
                    let (disc_shutdown_tx, disc_shutdown_rx) = watch::channel(false);
                    let (new_handle, new_task) = discovery::spawn_lan_discovery_service(
                        self.config.network.discovery_port,
                        self.config.network.tcp_port,
                        self.linux_pubkey_fp.clone(),
                        self.lan_event_tx.clone(),
                        disc_shutdown_rx,
                    );
                    self.lan_discovery = new_handle;
                    self.lan_discovery_task = Some(new_task);
                    self.lan_discovery_shutdown_tx = disc_shutdown_tx;
                    if self.config.network.auto_connect_lan
                        && self.config.network.normalized_connection_mode() != "hotspot"
                    {
                        self.lan_discovery.trigger_probe();
                    }
                }

                if mac_changed || cooldown_changed {
                    self.bt_monitor_handle.abort();
                    self.bt_monitor_handle = ble::spawn_bt_reconnect_monitor(
                        self.system_dbus.clone(),
                        self.config.device.mac_address.clone(),
                        self.config.network.reconnect_cooldown_secs,
                        self.bt_resume_tx.clone(),
                    );
                }
                if mac_changed {
                    let next_mac = (!self.config.device.mac_address.trim().is_empty())
                        .then(|| self.config.device.mac_address.clone());
                    self.hid_rx = HidWatchdog::spawn(next_mac);
                    self.hid_watch_active = true;
                    self.telemetry.hid_connected = *self.hid_rx.borrow_and_update();
                    self.publish_telemetry();
                }

                match self.config_snapshot_json() {
                    Ok(snapshot) => {
                        let _ = self.events_tx.send(IpcEvent {
                            event: "config.changed".to_string(),
                            data: snapshot.clone(),
                        });
                        let _ = reply.send(Ok(snapshot));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::internal(err.to_string())));
                    }
                }
            }

            DaemonCommand::SendClipboard { mime, data, reply } => {
                let Some(session) = self.active_session.as_ref() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                if data.len() as u64 > MAX_SPOOL_BYTES {
                    let _ = reply.send(Err(CommandError::invalid_params(
                        "clipboard payload exceeds 512 MiB cap",
                    )));
                    return;
                }
                let echo_hash = compute_payload_echo_hash(&mime, &data);
                let req = OutboundClipboardRequest {
                    payload: ClipboardPayload::Memory { mime, data },
                    echo_hash,
                };
                match session.manual_clip_tx.try_send(req) {
                    Ok(()) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(_) => {
                        let _ = reply.send(Err(CommandError::new(
                            5003,
                            "clipboard worker busy or unavailable",
                        )));
                    }
                }
            }

            DaemonCommand::StartStream {
                max_fps,
                bitrate_mbps,
                codec,
                reply,
            } => {
                let Some(session) = self.active_session.as_mut() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                if session.pending_stream.is_some() {
                    let _ = reply.send(Err(CommandError::new(
                        5006,
                        "stream start already pending",
                    )));
                    return;
                }

                let fps = max_fps.unwrap_or(self.config.streaming.max_fps);
                let bitrate = bitrate_mbps.unwrap_or(self.config.streaming.bitrate_mbps);
                let codec_id =
                    codec.unwrap_or_else(|| codec_from_mime(&self.config.streaming.codec_mime));
                let req = ControlMessage::StreamReq {
                    max_fps: fps,
                    bitrate_mbps: bitrate,
                    codec: codec_id,
                };
                if session
                    .sender
                    .try_send_high(Frame::ctrl_urgent(req.encode()))
                    .is_err()
                {
                    let _ = reply.send(Err(CommandError::internal("failed to send STREAM_REQ")));
                    return;
                }

                session.pending_stream = Some(PendingStreamStart {
                    codec: codec_id,
                    reply,
                    deadline: Instant::now() + STREAM_ACK_TIMEOUT,
                });
            }

            DaemonCommand::StopStream { reply } => {
                let Some(session) = self.active_session.as_mut() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                let _ = session
                    .sender
                    .try_send_high(Frame::ctrl_urgent(ControlMessage::StreamStop.encode()));
                let _ = session.media_cmd_tx.try_send(MediaWorkerCmd::Stop);
                session.stream_active = false;
                let _ = self.events_tx.send(IpcEvent {
                    event: "stream.state".to_string(),
                    data: json!({ "active": false, "width": 0, "height": 0 }),
                });
                let _ = reply.send(Ok(()));
            }

            DaemonCommand::DiscoverDevices {
                timeout_secs,
                reply,
            } => {
                let dbus = self.system_dbus.clone();
                let uuid = self.config.device.service_uuid.clone();
                tokio::spawn(async move {
                    match ble::discover_controid_devices(&dbus, &uuid, timeout_secs).await {
                        Ok(devices) => {
                            let list: Vec<serde_json::Value> = devices
                                .into_iter()
                                .map(|dev| {
                                    json!({
                                        "mac": dev.mac,
                                        "mac_address": dev.mac,
                                        "name": dev.name,
                                        "alias": dev.name,
                                        "paired": dev.paired,
                                        "connected": dev.connected,
                                    })
                                })
                                .collect();
                            let _ = reply.send(Ok(json!({ "devices": list })));
                        }
                        Err(err) => {
                            let _ = reply.send(Err(CommandError::internal(err.to_string())));
                        }
                    }
                });
            }

            DaemonCommand::DiscoverLanDevices {
                timeout_secs,
                reply,
            } => {
                let discovery = self.lan_discovery.clone();
                let linux_fp = self.linux_pubkey_fp.clone();
                tokio::spawn(async move {
                    let mut peers = discovery
                        .probe_once(Duration::from_secs(timeout_secs))
                        .await;
                    peers.sort_by(|a, b| {
                        let a_paired = a.paired_fp.as_deref() == Some(linux_fp.as_str());
                        let b_paired = b.paired_fp.as_deref() == Some(linux_fp.as_str());
                        b_paired
                            .cmp(&a_paired)
                            .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
                            .then_with(|| a.ip.cmp(&b.ip))
                    });
                    let list: Vec<serde_json::Value> = peers
                        .into_iter()
                        .map(|peer| {
                            let paired = peer.paired_fp.as_deref() == Some(linux_fp.as_str());
                            json!({
                                "ip": peer.ip,
                                "host": peer.ip,
                                "port": peer.port,
                                "name": peer.device_name,
                                "device_name": peer.device_name,
                                "paired": paired,
                                "paired_fp": peer.paired_fp,
                                "hotspot_active": peer.hotspot_active,
                                "hotspot_ssid": peer.hotspot_ssid,
                                "request_connect": peer.request_connect,
                                "last_seen_ms": peer.last_seen_ms,
                            })
                        })
                        .collect();
                    let _ = reply.send(Ok(json!({ "devices": list })));
                });
            }

            DaemonCommand::MountFiles { mount_point, reply } => {
                let files = self.files.clone();
                tokio::spawn(async move {
                    let res = files.mount(mount_point).await.and_then(|st| {
                        serde_json::to_value(st).map_err(|e| CommandError::internal(e.to_string()))
                    });
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::UnmountFiles { reply } => {
                let files = self.files.clone();
                tokio::spawn(async move {
                    let res = files.unmount().await.and_then(|st| {
                        serde_json::to_value(st).map_err(|e| CommandError::internal(e.to_string()))
                    });
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::FilesStatus { reply } => {
                let files = self.files.clone();
                tokio::spawn(async move {
                    let res = files.status().await.and_then(|st| {
                        serde_json::to_value(st).map_err(|e| CommandError::internal(e.to_string()))
                    });
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::SendRemoteKey { keycode, reply } => {
                let Some(session) = self.active_session.as_ref() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                let down = match (RemoteInputEvent::Key {
                    action: 0,
                    keycode,
                    metastate: 0,
                    repeat: 0,
                })
                .encode()
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::internal(err.to_string())));
                        return;
                    }
                };
                let up = match (RemoteInputEvent::Key {
                    action: 1,
                    keycode,
                    metastate: 0,
                    repeat: 0,
                })
                .encode()
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::internal(err.to_string())));
                        return;
                    }
                };
                if session
                    .sender
                    .try_send_high(Frame::new(CHANNEL_REMOTE_INPUT, 0, FLAG_URGENT, 0, down))
                    .is_err()
                    || session
                        .sender
                        .try_send_high(Frame::new(CHANNEL_REMOTE_INPUT, 0, FLAG_URGENT, 0, up))
                        .is_err()
                {
                    let _ = reply.send(Err(CommandError::internal(
                        "failed to send remote key event",
                    )));
                    return;
                }
                let _ = reply.send(Ok(()));
            }

            DaemonCommand::NotificationsList { reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let res = continuity
                        .list_notifications()
                        .await
                        .map(|list| json!({ "notifications": list }));
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::NotificationsDismiss { key, reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let _ = reply.send(continuity.dismiss_notification(key).await);
                });
            }

            DaemonCommand::NotificationsReply { key, text, reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let _ = reply.send(continuity.reply_notification(key, text).await);
                });
            }

            DaemonCommand::NotificationsAction {
                key,
                action_id,
                reply,
            } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let _ = reply.send(continuity.invoke_notification_action(key, action_id).await);
                });
            }

            DaemonCommand::HandoffOpen { url, title, reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let _ = reply.send(continuity.handoff_open(url, title).await);
                });
            }

            DaemonCommand::FindPhone {
                active,
                duration_secs,
                reply,
            } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let res = continuity
                        .find_phone(active, duration_secs)
                        .await
                        .map(|is_active| json!({ "active": is_active }));
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::PhoneMediaStatus { reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let res = continuity.phone_media_status().await.and_then(|st| {
                        serde_json::to_value(st).map_err(|e| CommandError::internal(e.to_string()))
                    });
                    let _ = reply.send(res);
                });
            }

            DaemonCommand::PhoneMediaControl { action, reply } => {
                let continuity = self.continuity.clone();
                tokio::spawn(async move {
                    let _ = reply.send(continuity.phone_media_control(action).await);
                });
            }

            DaemonCommand::SendFile { path, reply } => {
                let file_drop = self.file_drop.clone();
                tokio::spawn(async move {
                    let _ = reply.send(file_drop.send_file(path).await);
                });
            }

            DaemonCommand::FileTransfers { reply } => {
                let file_drop = self.file_drop.clone();
                tokio::spawn(async move {
                    let _ = reply.send(file_drop.list_transfers().await);
                });
            }

            DaemonCommand::SendRemoteInput { event, reply } => {
                let Some(session) = self.active_session.as_ref() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                let encoded = match event.encode() {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let _ = reply.send(Err(CommandError::invalid_params(err.to_string())));
                        return;
                    }
                };
                if session
                    .sender
                    .try_send_high(Frame::new(
                        CHANNEL_REMOTE_INPUT,
                        0,
                        FLAG_URGENT,
                        0,
                        encoded,
                    ))
                    .is_err()
                {
                    let _ = reply.send(Err(CommandError::new(
                        5003,
                        "remote input queue busy or unavailable",
                    )));
                    return;
                }
                let _ = reply.send(Ok(()));
            }

            DaemonCommand::SendRemoteText { text, reply } => {
                let Some(session) = self.active_session.as_ref() else {
                    let _ = reply.send(Err(CommandError::not_connected()));
                    return;
                };
                if text.is_empty() {
                    let _ = reply.send(Err(CommandError::invalid_params("text cannot be empty")));
                    return;
                }
                let mut frames = Vec::new();
                for chunk in chunk_utf8_max_bytes(&text, 1024) {
                    let encoded = match (RemoteInputEvent::Text {
                        text: chunk.to_string(),
                    })
                    .encode()
                    {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            let _ = reply.send(Err(CommandError::invalid_params(err.to_string())));
                            return;
                        }
                    };
                    frames.push(Frame::new(
                        CHANNEL_REMOTE_INPUT,
                        0,
                        FLAG_URGENT,
                        0,
                        encoded,
                    ));
                }
                let sender = session.sender.clone();
                tokio::spawn(async move {
                    for frame in frames {
                        if sender.send_high(frame).await.is_err() {
                            let _ = reply.send(Err(CommandError::not_connected()));
                            return;
                        }
                    }
                    let _ = reply.send(Ok(()));
                });
            }
        }
    }

    async fn handle_ctrl_frame(&mut self, frame: Frame) {
        let Ok(msg) = ControlMessage::decode(&frame.payload) else {
            return;
        };

        let Some(session) = self.active_session.as_mut() else {
            return;
        };
        session.last_ctrl_rx = Instant::now();

        match msg {
            ControlMessage::DeviceStatus {
                battery_pct,
                charging,
                tethering,
                hid_connected,
            } => {
                self.telemetry.battery = Some(battery_pct);
                self.telemetry.charging = charging;
                self.telemetry.tethering = tethering;
                self.telemetry.hid_connected = hid_connected || *self.hid_rx.borrow();
                self.publish_telemetry();
                if let Some(alert) = self.battery_alerts.evaluate(battery_pct, charging)
                    && self.config.continuity.battery_alerts
                    && let Some(dbus) = self.session_dbus.clone()
                {
                    match alert {
                        BatteryAlert::Low { pct } => {
                            let body = format!("Phone battery is at {pct}%. Connect a charger.");
                            notify::notify_fire_and_forget(dbus, "Phone Battery Low", &body, 2);
                        }
                        BatteryAlert::Full { pct } => {
                            let body = format!("Phone battery is fully charged ({pct}%).");
                            notify::notify_fire_and_forget(dbus, "Phone Battery Full", &body, 1);
                        }
                    }
                }
            }
            ControlMessage::StreamAck {
                status,
                width,
                height,
            } => {
                let pending = session.pending_stream.take();
                if status == 0 {
                    let codec = pending
                        .as_ref()
                        .map(|p| p.codec)
                        .unwrap_or_else(|| codec_from_mime(&self.config.streaming.codec_mime));
                    let _ = session.media_cmd_tx.try_send(MediaWorkerCmd::Start(codec));
                    session.stream_active = true;
                    let _ = self.events_tx.send(IpcEvent {
                        event: "stream.state".to_string(),
                        data: json!({ "active": true, "width": width, "height": height }),
                    });
                    if let Some(p) = pending {
                        let _ = p.reply.send(Ok(json!({
                            "active": true,
                            "width": width,
                            "height": height,
                        })));
                    }
                } else if let Some(p) = pending {
                    let _ = p.reply.send(Err(CommandError::new(
                        5005,
                        format!("peer rejected stream start (status=0x{status:02x})"),
                    )));
                }
            }
            ControlMessage::StreamStopped => {
                session.stream_active = false;
                let _ = session.media_cmd_tx.try_send(MediaWorkerCmd::Stop);
                let _ = self.events_tx.send(IpcEvent {
                    event: "stream.state".to_string(),
                    data: json!({ "active": false, "width": 0, "height": 0 }),
                });
            }
            ControlMessage::Heartbeat { .. } | ControlMessage::CreditGrant { .. } | ControlMessage::Ack { .. } => {}
            _ => {}
        }
    }
}

struct ConnectPipelineCtx {
    config: AppConfig,
    system_dbus: zbus::Connection,
    identity_key: Arc<IdentityKeyPair>,
    lan_discovery: LanDiscoveryHandle,
    linux_pubkey_fp: String,
    force_hotspot: bool,
    priority_lan_host: Option<String>,
    tx: mpsc::Sender<ConnectOutcome>,
}

enum TcpL7Result {
    Connected {
        framed: Box<Framed<TcpStream, ProtocolCodec>>,
        verified_peer_pubkey: Option<[u8; 32]>,
        encrypted: bool,
    },
    FatalReject {
        message: String,
    },
    Retryable(String),
}

fn build_lan_candidates(
    priority_lan_host: Option<&str>,
    cached_peers: &[DiscoveredLanPeer],
    direct_host: &str,
    default_tcp_port: u16,
    linux_pubkey_fp: &str,
) -> Vec<(String, u16)> {
    let mut sorted_peers = cached_peers.to_vec();
    sorted_peers.sort_by(|a, b| {
        let a_paired = a.paired_fp.as_deref() == Some(linux_pubkey_fp);
        let b_paired = b.paired_fp.as_deref() == Some(linux_pubkey_fp);
        b_paired
            .cmp(&a_paired)
            .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
            .then_with(|| a.ip.cmp(&b.ip))
    });

    let mut candidates: Vec<(String, u16)> = Vec::new();
    let mut push_unique = |raw_host: &str, port: u16| {
        let host = raw_host.trim();
        if host.is_empty() || candidates.iter().any(|(h, _)| h == host) {
            return;
        }
        let effective_port = if port > 0 { port } else { default_tcp_port };
        candidates.push((host.to_string(), effective_port));
    };

    if let Some(prio) = priority_lan_host {
        let trimmed = prio.trim();
        if !trimmed.is_empty() {
            let port = sorted_peers
                .iter()
                .find(|p| p.ip == trimmed)
                .map(|p| p.port)
                .filter(|&p| p > 0)
                .unwrap_or(default_tcp_port);
            push_unique(trimmed, port);
        }
    }

    for peer in &sorted_peers {
        push_unique(&peer.ip, peer.port);
    }

    push_unique(direct_host, default_tcp_port);
    candidates
}

fn build_gateway_candidates(
    ap_ip: Option<&str>,
    nm_gateway: Option<&str>,
    configured_gateway: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for raw in [ap_ip, nm_gateway, Some(configured_gateway)]
        .into_iter()
        .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn resolve_effective_hotspot_ssid(
    network_info: Option<&ble::PeerNetworkInfo>,
    configured_ssid: &str,
) -> String {
    network_info
        .map(|info| info.ssid.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| configured_ssid.trim())
        .to_string()
}

async fn tcp_connect_with_retry(
    host: &str,
    port: u16,
    timeout_dur: Duration,
    retry_on_refused: bool,
) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(timeout_dur, TcpStream::connect((host, port))).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) if retry_on_refused && err.kind() == ErrorKind::ConnectionRefused => {
            tokio::time::sleep(LAN_CONNECTION_REFUSED_RETRY_DELAY).await;
            match tokio::time::timeout(timeout_dur, TcpStream::connect((host, port))).await {
                Ok(Ok(stream)) => Ok(stream),
                Ok(Err(err2)) => Err(err2),
                Err(_) => Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "TCP connect timed out",
                )),
            }
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(std::io::Error::new(
            ErrorKind::TimedOut,
            "TCP connect timed out",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_tcp_and_l7(
    host: &str,
    port: u16,
    timeout_dur: Duration,
    retry_on_refused: bool,
    identity_key: &IdentityKeyPair,
    expected_peer: Option<[u8; 32]>,
    require_encryption: bool,
    tx: &mpsc::Sender<ConnectOutcome>,
) -> TcpL7Result {
    let tcp_stream = match tcp_connect_with_retry(host, port, timeout_dur, retry_on_refused).await {
        Ok(stream) => stream,
        Err(err) => {
            return TcpL7Result::Retryable(format!("TCP connect to {host}:{port} failed: {err}"));
        }
    };

    let _ = tcp_stream.set_nodelay(true);
    let _ = tx
        .send(ConnectOutcome::Progress(DaemonLinkState::Authenticating))
        .await;
    let mut framed = Framed::new(tcp_stream, ProtocolCodec::new());

    match perform_l7_handshake(&mut framed, identity_key, expected_peer, require_encryption).await {
        Ok(outcome) => TcpL7Result::Connected {
            framed: Box::new(framed),
            verified_peer_pubkey: outcome.verified_peer_pubkey,
            encrypted: outcome.encrypted,
        },
        Err(HandshakeError::Rejected) => TcpL7Result::FatalReject {
            message: "Autenticación rechazada por Android (clave TOFU distinta o revocada). Revoca la clave en Android y vuelve a emparejar.".to_string(),
        },
        Err(HandshakeError::PeerKeyMismatch) => TcpL7Result::FatalReject {
            message: "La clave pública del dispositivo Android no coincide con peer_ed25519_pubkey_hex en config.toml. Revoca o limpia la clave para re-emparejar.".to_string(),
        },
        Err(HandshakeError::EncryptionRequired) => TcpL7Result::FatalReject {
            message: "Android solicitó handshake legacy sin cifrar (v1), pero require_encryption = true está activo. Actualiza la app Controid en Android o desactiva network.require_encryption temporalmente en config.toml.".to_string(),
        },
        Err(HandshakeError::InvalidServerSignature) => TcpL7Result::FatalReject {
            message: "Falló la verificación de la firma Ed25519 del servidor Android durante el handshake. Verifica la identidad del dispositivo o limpia peer_ed25519_pubkey_hex en config.toml para re-emparejar.".to_string(),
        },
        Err(err) => TcpL7Result::Retryable(format!("L7 handshake with {host}:{port} failed: {err}")),
    }
}

struct HotspotTcpConnected {
    framed: Box<Framed<TcpStream, ProtocolCodec>>,
    verified_peer_pubkey: Option<[u8; 32]>,
    encrypted: bool,
    gateway: String,
}

async fn connect_hotspot_gateway_candidates(
    candidates: &[String],
    port: u16,
    max_rounds: usize,
    identity_key: &IdentityKeyPair,
    expected_peer: Option<[u8; 32]>,
    require_encryption: bool,
    tx: &mpsc::Sender<ConnectOutcome>,
) -> std::result::Result<HotspotTcpConnected, (bool, String)> {
    if candidates.is_empty() {
        return Err((
            false,
            "No hotspot gateway IP candidates available".to_string(),
        ));
    }

    let cutoff = Instant::now() + HOTSPOT_CONNECT_CUTOFF;
    let mut last_err = "Unable to connect to Android hotspot gateway".to_string();

    for round in 0..max_rounds {
        if tx.is_closed() || Instant::now() >= cutoff {
            break;
        }

        for gateway in candidates {
            let now = Instant::now();
            if tx.is_closed() || now >= cutoff {
                break;
            }
            let remaining = cutoff.saturating_duration_since(now);
            let attempt_timeout = HOTSPOT_TCP_ATTEMPT_TIMEOUT.min(remaining);
            if attempt_timeout.is_zero() {
                break;
            }

            match try_tcp_and_l7(
                gateway,
                port,
                attempt_timeout,
                false,
                identity_key,
                expected_peer,
                require_encryption,
                tx,
            )
            .await
            {
                TcpL7Result::Connected {
                    framed,
                    verified_peer_pubkey,
                    encrypted,
                } => {
                    return Ok(HotspotTcpConnected {
                        framed,
                        verified_peer_pubkey,
                        encrypted,
                        gateway: gateway.clone(),
                    });
                }
                TcpL7Result::FatalReject { message } => return Err((true, message)),
                TcpL7Result::Retryable(msg) => {
                    debug!(round, gateway = %gateway, port, error = %msg, "hotspot TCP/L7 attempt failed");
                    last_err = msg;
                }
            }
        }

        if round + 1 < max_rounds && !tx.is_closed() && Instant::now() < cutoff {
            let _ = tx
                .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
                .await;
            let remaining = cutoff.saturating_duration_since(Instant::now());
            tokio::time::sleep(HOTSPOT_TCP_ROUND_DELAY.min(remaining)).await;
        }
    }

    Err((false, last_err))
}

struct HotspotConnectTarget<'a> {
    ssid: String,
    network_info: Option<&'a ble::PeerNetworkInfo>,
    configured_gateway: &'a str,
    default_tcp_port: u16,
    gateway_wait_timeout: Duration,
    max_rounds: usize,
    require_encryption: bool,
}

async fn connect_over_active_hotspot_wifi(
    target: HotspotConnectTarget<'_>,
    system_dbus: &zbus::Connection,
    identity_key: &IdentityKeyPair,
    expected_peer: Option<[u8; 32]>,
    tx: &mpsc::Sender<ConnectOutcome>,
) -> std::result::Result<ConnectOutcome, (bool, String)> {
    let nm_gateway = network::wait_for_wifi_ipv4_gateway(
        system_dbus,
        &target.ssid,
        target.gateway_wait_timeout,
    )
    .await
    .ok()
    .flatten();

    let candidates = build_gateway_candidates(
        target.network_info.map(|i| i.ap_ip.as_str()),
        nm_gateway.as_deref(),
        target.configured_gateway,
    );
    let port = target
        .network_info
        .map(|i| i.port)
        .filter(|&p| p > 0)
        .unwrap_or(target.default_tcp_port);

    let HotspotTcpConnected {
        framed,
        verified_peer_pubkey,
        encrypted,
        gateway,
    } = connect_hotspot_gateway_candidates(
        &candidates,
        port,
        target.max_rounds,
        identity_key,
        expected_peer,
        target.require_encryption,
        tx,
    )
    .await?;

    info!(ssid = %target.ssid, gateway = %gateway, port, encrypted, "connected over Android hotspot");
    Ok(ConnectOutcome::Connected {
        framed,
        verified_peer_pubkey,
        encrypted,
        transport: ConnectTransport::Hotspot {
            ssid: target.ssid,
            gateway: gateway.clone(),
        },
        active_host: gateway,
    })
}

fn push_unique_ip(list: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !list.iter().any(|existing| existing == trimmed) {
        list.push(trimmed.to_string());
    }
}

fn format_lan_failure_message(
    intercepted: Option<(&str, &str)>,
    ble_lan_target: Option<(&str, u16)>,
    auto_hotspot: bool,
    last_err: Option<&str>,
) -> String {
    if let Some((ip, iface)) = intercepted {
        if iface.to_ascii_lowercase().starts_with("tailscale") {
            return format!(
                "La ruta hacia {ip} está interceptada por {iface} (Tailscale Exit Node sin acceso LAN). Ejecuta en terminal: sudo tailscale set --exit-node-allow-lan-access=true"
            );
        }
        return format!(
            "La ruta hacia {ip} está interceptada por la VPN ({iface}). Habilita acceso a red local (LAN) en tu VPN."
        );
    }

    if let Some((lan_ip, port)) = ble_lan_target {
        let err = last_err.unwrap_or("conexión rechazada o tiempo agotado");
        if !auto_hotspot {
            return format!(
                "Android detectado por BLE en {lan_ip}:{port}, pero no responde por TCP ({err}); revisa firewall/aislamiento AP o habilita 'auto_hotspot'"
            );
        }
        return format!(
            "Android detectado por BLE en {lan_ip}:{port}, pero no responde por TCP ({err}); revisa firewall o aislamiento AP"
        );
    }

    if !auto_hotspot {
        return "Android no encontrado en la red Wi-Fi local (hotspot automático desactivado; activa el hotspot manualmente o habilita 'auto_hotspot' en Ajustes)".to_string();
    }

    last_err.map(ToOwned::to_owned).unwrap_or_else(|| {
        "Android no encontrado en la red Wi-Fi LAN (el modo 'lan' no permite activar el hotspot)"
            .to_string()
    })
}

async fn classify_lan_failure_message(
    failed_ips: &[String],
    auto_hotspot: bool,
    last_err: Option<&str>,
    ble_lan_target: Option<(&str, u16)>,
) -> String {
    let mut intercepted: Option<(String, String)> = None;
    let mut seen: Vec<&str> = Vec::new();
    for raw in failed_ips {
        let ip = raw.trim();
        if ip.is_empty() || seen.contains(&ip) {
            continue;
        }
        seen.push(ip);
        if let Some(iface) = network::detect_vpn_route_intercept(ip).await {
            intercepted = Some((ip.to_string(), iface));
            break;
        }
    }
    format_lan_failure_message(
        intercepted
            .as_ref()
            .map(|(ip, iface)| (ip.as_str(), iface.as_str())),
        ble_lan_target,
        auto_hotspot,
        last_err,
    )
}

fn chunk_utf8_max_bytes(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.is_empty() || max_bytes == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let mut end = (start + max_bytes).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            if let Some(ch) = text[start..].chars().next() {
                end = start + ch.len_utf8();
            } else {
                break;
            }
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

async fn emit_failed(
    tx: &mpsc::Sender<ConnectOutcome>,
    message: impl Into<String>,
    tethering_code: Option<String>,
    no_retry: bool,
) {
    let _ = tx
        .send(ConnectOutcome::Failed {
            message: message.into(),
            tethering_code,
            no_retry,
        })
        .await;
}

async fn run_connect_pipeline(ctx: ConnectPipelineCtx) {
    let ConnectPipelineCtx {
        config,
        system_dbus,
        identity_key,
        lan_discovery,
        linux_pubkey_fp,
        force_hotspot,
        priority_lan_host,
        tx,
    } = ctx;

    let expected_peer = match config.peer_pubkey_bytes() {
        Ok(k) => k,
        Err(err) => {
            emit_failed(&tx, err.to_string(), None, true).await;
            return;
        }
    };

    let mode = if force_hotspot {
        "hotspot"
    } else {
        config.network.normalized_connection_mode()
    };

    let mut last_lan_err: Option<String> = None;
    let mut probed_net_info: Option<ble::PeerNetworkInfo> = None;
    let mut failed_lan_ips: Vec<String> = Vec::new();
    push_unique_ip(&mut failed_lan_ips, &config.network.direct_host);

    // Phase A: LAN phase (when !force_hotspot && mode != "hotspot")
    if !force_hotspot && mode != "hotspot" {
        let _ = tx
            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
            .await;

        let mut peers = lan_discovery
            .cached_peers(LAN_DISCOVERY_CACHE_MAX_AGE)
            .await;
        if peers.is_empty() {
            peers = lan_discovery.probe_once(LAN_DISCOVERY_PROBE_TIMEOUT).await;
        }

        let candidates = build_lan_candidates(
            priority_lan_host.as_deref(),
            &peers,
            &config.network.direct_host,
            config.network.tcp_port,
            &linux_pubkey_fp,
        );

        if candidates.is_empty() {
            info!(mode, "Phase A LAN discovery found no candidates");
        } else {
            info!(
                mode,
                candidate_count = candidates.len(),
                ?candidates,
                "Phase A LAN TCP/L7 candidates"
            );
        }

        for (host, port) in candidates {
            if tx.is_closed() {
                return;
            }
            match try_tcp_and_l7(
                &host,
                port,
                LAN_TCP_PROBE_TIMEOUT,
                true,
                &identity_key,
                expected_peer,
                config.network.require_encryption,
                &tx,
            )
            .await
            {
                TcpL7Result::Connected {
                    framed,
                    verified_peer_pubkey,
                    encrypted,
                } => {
                    info!(host = %host, port, encrypted, "connected over Wi-Fi LAN");
                    let _ = tx
                        .send(ConnectOutcome::Connected {
                            framed,
                            verified_peer_pubkey,
                            encrypted,
                            transport: ConnectTransport::Lan { host: host.clone() },
                            active_host: host,
                        })
                        .await;
                    return;
                }
                TcpL7Result::FatalReject { message } => {
                    emit_failed(&tx, message, None, true).await;
                    return;
                }
                TcpL7Result::Retryable(msg) => {
                    warn!(host = %host, port, error = %msg, "Phase A LAN candidate unreachable");
                    push_unique_ip(&mut failed_lan_ips, &host);
                    last_lan_err = Some(msg);
                }
            }
        }
    }

    // Phase B: Passive BLE NetworkInfo probe (when LAN failed && !mac_address.is_empty() && mode == "auto" && !force_hotspot)
    if !force_hotspot && mode == "auto" && !config.device.mac_address.trim().is_empty() {
        let _ = tx
            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingBle))
            .await;

        match tokio::time::timeout(
            BLE_PROBE_TIMEOUT,
            ble::probe_network_info(
                &system_dbus,
                &config.device.mac_address,
                &config.device.service_uuid,
                &identity_key,
            ),
        )
        .await
        {
            Ok(Ok((active_mac, active_paired, maybe_info))) => {
                let _ = tx
                    .send(ConnectOutcome::MacDiscovered {
                        mac: active_mac.clone(),
                        paired: active_paired,
                    })
                    .await;

                if let Some(net_info) = maybe_info {
                    info!(
                        mac = %active_mac,
                        paired = active_paired,
                        lan_ip = %net_info.lan_ip,
                        ap_ip = %net_info.ap_ip,
                        vpn_ip = %net_info.vpn_ip,
                        port = net_info.port,
                        wifi = net_info.wifi,
                        ap = net_info.ap,
                        ssid = %net_info.ssid,
                        "Phase B BLE NetworkInfo probed"
                    );
                    probed_net_info = Some(net_info.clone());
                    let port = if net_info.port > 0 {
                        net_info.port
                    } else {
                        config.network.tcp_port
                    };

                    let lan_ip = net_info.lan_ip.trim();
                    if !lan_ip.is_empty() {
                        let _ = tx
                            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
                            .await;
                        match try_tcp_and_l7(
                            lan_ip,
                            port,
                            LAN_TCP_PROBE_TIMEOUT,
                            true,
                            &identity_key,
                            expected_peer,
                            config.network.require_encryption,
                            &tx,
                        )
                        .await
                        {
                            TcpL7Result::Connected {
                                framed,
                                verified_peer_pubkey,
                                encrypted,
                            } => {
                                let host = lan_ip.to_string();
                                info!(host = %host, port, encrypted, "connected over LAN IP from BLE NetworkInfo");
                                let _ = tx
                                    .send(ConnectOutcome::Connected {
                                        framed,
                                        verified_peer_pubkey,
                                        encrypted,
                                        transport: ConnectTransport::Lan { host: host.clone() },
                                        active_host: host,
                                    })
                                    .await;
                                return;
                            }
                            TcpL7Result::FatalReject { message } => {
                                emit_failed(&tx, message, None, true).await;
                                return;
                            }
                            TcpL7Result::Retryable(msg) => {
                                warn!(host = %lan_ip, port, error = %msg, "BLE NetworkInfo lan_ip unreachable");
                                push_unique_ip(&mut failed_lan_ips, lan_ip);
                                last_lan_err = Some(msg);
                            }
                        }
                    }

                    let vpn_ip = net_info.vpn_ip.trim();
                    if !vpn_ip.is_empty() && vpn_ip != lan_ip {
                        info!(host = %vpn_ip, port, "attempting VPN IP fallback from BLE NetworkInfo");
                        let _ = tx
                            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
                            .await;
                        match try_tcp_and_l7(
                            vpn_ip,
                            port,
                            LAN_TCP_PROBE_TIMEOUT,
                            true,
                            &identity_key,
                            expected_peer,
                            config.network.require_encryption,
                            &tx,
                        )
                        .await
                        {
                            TcpL7Result::Connected {
                                framed,
                                verified_peer_pubkey,
                                encrypted,
                            } => {
                                let host = vpn_ip.to_string();
                                info!(host = %host, port, encrypted, "connected over VPN IP fallback from BLE NetworkInfo");
                                let _ = tx
                                    .send(ConnectOutcome::Connected {
                                        framed,
                                        verified_peer_pubkey,
                                        encrypted,
                                        transport: ConnectTransport::Lan { host: host.clone() },
                                        active_host: host,
                                    })
                                    .await;
                                return;
                            }
                            TcpL7Result::FatalReject { message } => {
                                emit_failed(&tx, message, None, true).await;
                                return;
                            }
                            TcpL7Result::Retryable(msg) => {
                                warn!(host = %vpn_ip, port, error = %msg, "BLE NetworkInfo vpn_ip fallback unreachable");
                                if last_lan_err.is_none() {
                                    last_lan_err = Some(msg);
                                }
                            }
                        }
                    }

                    let ap_ip = net_info.ap_ip.trim();
                    if net_info.ap && !ap_ip.is_empty() {
                        let ssid_active = !net_info.ssid.trim().is_empty()
                            && network::is_ssid_active(&system_dbus, net_info.ssid.trim())
                                .await
                                .unwrap_or(false);
                        let _ = tx
                            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
                            .await;
                        let probe_timeout = if ssid_active {
                            LAN_TCP_PROBE_TIMEOUT
                        } else {
                            Duration::from_millis(1500)
                        };
                        match try_tcp_and_l7(
                            ap_ip,
                            port,
                            probe_timeout,
                            false,
                            &identity_key,
                            expected_peer,
                            config.network.require_encryption,
                            &tx,
                        )
                        .await
                        {
                            TcpL7Result::Connected {
                                framed,
                                verified_peer_pubkey,
                                encrypted,
                            } => {
                                let effective_ssid = resolve_effective_hotspot_ssid(
                                    Some(&net_info),
                                    &config.device.hotspot_ssid,
                                );
                                let gateway = ap_ip.to_string();
                                info!(gateway = %gateway, ssid = %effective_ssid, port, encrypted, "connected over AP IP from BLE NetworkInfo");
                                let _ = tx
                                    .send(ConnectOutcome::Connected {
                                        framed,
                                        verified_peer_pubkey,
                                        encrypted,
                                        transport: ConnectTransport::Hotspot {
                                            ssid: effective_ssid,
                                            gateway: gateway.clone(),
                                        },
                                        active_host: gateway,
                                    })
                                    .await;
                                return;
                            }
                            TcpL7Result::FatalReject { message } => {
                                emit_failed(&tx, message, None, true).await;
                                return;
                            }
                            TcpL7Result::Retryable(msg) => {
                                warn!(ap_ip = %ap_ip, ssid_active, error = %msg, "BLE NetworkInfo ap_ip unreachable");
                            }
                        }
                    }
                } else {
                    info!(
                        mac = %active_mac,
                        paired = active_paired,
                        "Phase B BLE NetworkInfo characteristic empty or unavailable"
                    );
                }
            }
            Ok(Err(err)) => {
                warn!(error = %err, "passive BLE NetworkInfo probe failed");
            }
            Err(_) => {
                warn!("passive BLE NetworkInfo probe timed out");
            }
        }
    }

    let ble_lan_target = probed_net_info.as_ref().and_then(|info| {
        let ip = info.lan_ip.trim();
        if ip.is_empty() {
            None
        } else {
            let port = if info.port > 0 {
                info.port
            } else {
                config.network.tcp_port
            };
            Some((ip, port))
        }
    });

    // Phase C: Hotspot gating
    if !force_hotspot && mode == "lan" {
        let msg = classify_lan_failure_message(
            &failed_lan_ips,
            true,
            last_lan_err.as_deref(),
            ble_lan_target,
        )
        .await;
        emit_failed(&tx, msg, None, false).await;
        return;
    }

    if !force_hotspot && mode == "auto" && !config.network.auto_hotspot {
        let manual_ssid =
            resolve_effective_hotspot_ssid(probed_net_info.as_ref(), &config.device.hotspot_ssid);
        let manual_active = !manual_ssid.is_empty()
            && network::is_ssid_active(&system_dbus, &manual_ssid)
                .await
                .unwrap_or(false);

        if manual_active {
            let _ = tx
                .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
                .await;
            match connect_over_active_hotspot_wifi(
                HotspotConnectTarget {
                    ssid: manual_ssid,
                    network_info: probed_net_info.as_ref(),
                    configured_gateway: &config.network.gateway_ip,
                    default_tcp_port: config.network.tcp_port,
                    gateway_wait_timeout: HOTSPOT_GATEWAY_WAIT_TIMEOUT,
                    max_rounds: HOTSPOT_TCP_ROUNDS,
                    require_encryption: config.network.require_encryption,
                },
                &system_dbus,
                &identity_key,
                expected_peer,
                &tx,
            )
            .await
            {
                Ok(outcome) => {
                    let _ = tx.send(outcome).await;
                }
                Err((no_retry, msg)) => {
                    emit_failed(&tx, msg, None, no_retry).await;
                }
            }
            return;
        }

        let msg = classify_lan_failure_message(
            &failed_lan_ips,
            false,
            last_lan_err.as_deref(),
            ble_lan_target,
        )
        .await;
        emit_failed(&tx, msg, None, true).await;
        return;
    }

    // Phase D: Hotspot phase (force_hotspot || mode == "hotspot" || (mode == "auto" && auto_hotspot))
    let pre_ssid =
        resolve_effective_hotspot_ssid(probed_net_info.as_ref(), &config.device.hotspot_ssid);
    if !pre_ssid.is_empty()
        && network::is_ssid_active(&system_dbus, &pre_ssid)
            .await
            .unwrap_or(false)
    {
        let _ = tx
            .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
            .await;
        match connect_over_active_hotspot_wifi(
            HotspotConnectTarget {
                ssid: pre_ssid.clone(),
                network_info: probed_net_info.as_ref(),
                configured_gateway: &config.network.gateway_ip,
                default_tcp_port: config.network.tcp_port,
                gateway_wait_timeout: Duration::from_secs(5),
                max_rounds: 2,
                require_encryption: config.network.require_encryption,
            },
            &system_dbus,
            &identity_key,
            expected_peer,
            &tx,
        )
        .await
        {
            Ok(outcome) => {
                let _ = tx.send(outcome).await;
                return;
            }
            Err((true, msg)) => {
                emit_failed(&tx, msg, None, true).await;
                return;
            }
            Err((false, err_msg)) => {
                debug!(ssid = %pre_ssid, error = %err_msg, "active hotspot SSID unreachable directly; triggering via BLE");
            }
        }
    }

    let _ = tx
        .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingBle))
        .await;

    let trigger_res = match tokio::time::timeout(
        BLE_TRIGGER_TIMEOUT,
        ble::trigger_hotspot_and_wait(
            &system_dbus,
            &config.device.mac_address,
            &config.device.service_uuid,
            &identity_key,
        ),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            let tethering_code = extract_tethering_error_code(&err);
            emit_failed(&tx, err.to_string(), tethering_code, false).await;
            return;
        }
        Err(_) => {
            emit_failed(&tx, "BLE hotspot trigger timed out after 45s", None, false).await;
            return;
        }
    };

    let _ = tx
        .send(ConnectOutcome::MacDiscovered {
            mac: trigger_res.mac.clone(),
            paired: trigger_res.paired,
        })
        .await;

    let effective_ssid = resolve_effective_hotspot_ssid(
        trigger_res.network_info.as_ref(),
        &config.device.hotspot_ssid,
    );
    if effective_ssid.is_empty() {
        emit_failed(
            &tx,
            "No se pudo determinar el SSID del hotspot (ni Android ni device.hotspot_ssid lo proporcionaron)",
            None,
            true,
        )
        .await;
        return;
    }

    let _ = tx
        .send(ConnectOutcome::Progress(DaemonLinkState::ConnectingWifi))
        .await;

    let already_on_effective = network::is_ssid_active(&system_dbus, &effective_ssid)
        .await
        .unwrap_or(false);
    if !already_on_effective
        && let Err(err) = network::connect_hotspot_ssid(
            &system_dbus,
            &effective_ssid,
            WIFI_CONNECT_TIMEOUT_SECS,
        )
        .await
    {
        emit_failed(&tx, err.to_string(), None, false).await;
        return;
    }

    match connect_over_active_hotspot_wifi(
        HotspotConnectTarget {
            ssid: effective_ssid,
            network_info: trigger_res.network_info.as_ref(),
            configured_gateway: &config.network.gateway_ip,
            default_tcp_port: config.network.tcp_port,
            gateway_wait_timeout: HOTSPOT_GATEWAY_WAIT_TIMEOUT,
            max_rounds: HOTSPOT_TCP_ROUNDS,
            require_encryption: config.network.require_encryption,
        },
        &system_dbus,
        &identity_key,
        expected_peer,
        &tx,
    )
    .await
    {
        Ok(outcome) => {
            let _ = tx.send(outcome).await;
        }
        Err((no_retry, msg)) => {
            emit_failed(&tx, msg, None, no_retry).await;
        }
    }
}

pub fn find_annexb_sync_nal_offset(data: &[u8], codec: u8) -> Option<usize> {
    let mut i = 0;
    while i + 3 < data.len() {
        let (start_code_len, nal_header) =
            if i + 4 < data.len() && data[i..i + 4] == [0x00, 0x00, 0x00, 0x01] {
                (4, data[i + 4])
            } else if data[i..i + 3] == [0x00, 0x00, 0x01] {
                (3, data[i + 3])
            } else {
                i += 1;
                continue;
            };

        let is_sync = match codec {
            CODEC_H264 => matches!(nal_header & 0x1F, 5 | 7 | 8),
            CODEC_H265 => matches!((nal_header >> 1) & 0x3F, 19 | 20 | 21 | 32 | 33 | 34),
            _ => false,
        };
        if is_sync {
            return Some(i);
        }
        i += start_code_len;
    }
    None
}

async fn run_media_worker(
    mut media_rx: mpsc::Receiver<Frame>,
    mut cmd_rx: mpsc::Receiver<MediaWorkerCmd>,
    sender: PrioritySender,
    events_tx: broadcast::Sender<IpcEvent>,
    media_needs_keyframe: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut sink: Option<MpvVideoSink> = None;
    let mut viewer_input_rx: Option<mpsc::Receiver<Bytes>> = None;
    let mut active_codec: u8 = CODEC_H264;

    loop {
        let viewer_input_fut = async {
            match viewer_input_rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<Bytes>>().await,
            }
        };

        tokio::select! {
            biased;

            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }

            maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                Some(MediaWorkerCmd::Start(codec)) => {
                    active_codec = codec;
                    media_needs_keyframe.store(false, Ordering::Release);
                    viewer_input_rx = None;
                    if let Some(prev) = sink.take() {
                        let _ = prev.stop().await;
                    }
                    match MpvVideoSink::start_interactive(codec).await {
                        Ok((s, rx)) => {
                            sink = Some(s);
                            viewer_input_rx = Some(rx);
                        }
                        Err(err) => warn!(error = %err, "failed to start video viewer sink"),
                    }
                }
                Some(MediaWorkerCmd::Stop) => {
                    viewer_input_rx = None;
                    if let Some(prev) = sink.take() {
                        let _ = prev.stop().await;
                    }
                }
                None => break,
            },

            maybe_input = viewer_input_fut => match maybe_input {
                Some(payload) => {
                    let frame = Frame::new(
                        CHANNEL_REMOTE_INPUT,
                        0,
                        FLAG_URGENT,
                        0,
                        BytesMut::from(payload.as_ref()),
                    );
                    if sender.try_send_high(frame).is_err() {
                        debug!("dropping remote input frame: queue full or closed");
                    }
                }
                None => {
                    viewer_input_rx = None;
                }
            },

            maybe_frame = media_rx.recv() => match maybe_frame {
                Some(frame) => {
                    if let Some(active_sink) = sink.as_mut() {
                        let payload: Bytes = if media_needs_keyframe.load(Ordering::Acquire) {
                            match find_annexb_sync_nal_offset(&frame.payload, active_codec) {
                                Some(offset) => {
                                    media_needs_keyframe.store(false, Ordering::Release);
                                    let frozen = frame.payload.freeze();
                                    if offset > 0 {
                                        frozen.slice(offset..)
                                    } else {
                                        frozen
                                    }
                                }
                                None => {
                                    debug!(
                                        stream_id = frame.stream_id,
                                        seq = frame.sequence_number,
                                        "dropping inter-frame media chunk while awaiting keyframe"
                                    );
                                    continue;
                                }
                            }
                        } else {
                            frame.payload.freeze()
                        };

                        if let Err(err) = active_sink.write_nal(payload).await {
                            warn!(error = %err, "video sink write failed; stopping stream");
                            viewer_input_rx = None;
                            if let Some(prev) = sink.take() {
                                let _ = prev.stop().await;
                            }
                            let _ = sender.try_send_high(Frame::ctrl_urgent(ControlMessage::StreamStop.encode()));
                            let _ = events_tx.send(IpcEvent {
                                event: "stream.state".to_string(),
                                data: json!({ "active": false, "width": 0, "height": 0 }),
                            });
                        }
                    }
                }
                None => break,
            }
        }
    }

    if let Some(active_sink) = sink.take() {
        let _ = active_sink.stop().await;
    }
}

async fn run_input_worker(
    mut input_rx: mpsc::Receiver<Frame>,
    compositor: Arc<dyn CompositorBackend>,
    hid_rx: watch::Receiver<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;

            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }

            maybe_frame = input_rx.recv() => match maybe_frame {
                Some(frame) => {
                    if *hid_rx.borrow() {
                        continue;
                    }
                    match InputFallbackEvent::decode(&frame.payload) {
                        Ok(ev) => {
                            if let Err(err) = compositor.inject_fallback_input(ev) {
                                debug!(error = %err, "uinput fallback injection failed");
                            }
                        }
                        Err(err) => {
                            debug!(error = %err, "invalid InputFallbackEvent payload");
                        }
                    }
                }
                None => break,
            }
        }
    }
}

pub fn compute_backoff_delay(retry_attempt: u32) -> Duration {
    let shift = retry_attempt.clamp(1, 6);
    let base_secs = 1u64 << shift; // 2s, 4s, 8s, 16s for attempts 1..=4
    let base_ms = base_secs * 1000;
    let jitter_max = (base_ms / 5).max(1);
    let jitter_ms = rand::rng().random_range(0..=jitter_max);
    Duration::from_millis(base_ms + jitter_ms)
}

pub fn codec_from_mime(mime: &str) -> u8 {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("hevc") || lower.contains("h265") || lower.contains("265") {
        CODEC_H265
    } else {
        CODEC_H264
    }
}

fn extract_tethering_error_code(err: &anyhow::Error) -> Option<String> {
    let msg = err.to_string();
    for code in ["0x80", "0x81", "0x82", "0x83", "0x84"] {
        if msg.contains(code) {
            return Some(code.to_string());
        }
    }
    None
}

fn current_timestamp_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u32
}

#[tokio::main]
async fn main() -> Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(env_filter).try_init();

    match purge_stale_spool_files().await {
        Ok(n) if n > 0 => info!(removed = n, "purged stale clipboard spool files on startup"),
        Ok(_) => {}
        Err(err) => warn!(error = %err, "failed to purge stale spool files on startup"),
    }

    let mut config = AppConfig::load_or_default().context("failed to load AppConfig")?;
    if config.network.discovery_port == 0 {
        config.network.discovery_port = discovery::DEFAULT_DISCOVERY_PORT;
    }
    let identity_key = Arc::new(
        AppConfig::load_or_generate_identity_key().context("failed to load identity keypair")?,
    );
    let linux_pubkey_fp = discovery::pubkey_fingerprint_hex(&identity_key.public_key_bytes());

    let system_dbus = zbus::Connection::system()
        .await
        .context("failed to connect to system D-Bus")?;
    let session_dbus = match zbus::Connection::session().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            warn!(error = %err, "session D-Bus unavailable; desktop notifications disabled");
            None
        }
    };

    let initial_mac = (!config.device.mac_address.trim().is_empty())
        .then(|| config.device.mac_address.clone());
    let mut hid_rx = HidWatchdog::spawn(initial_mac);

    let initial_telemetry = DaemonTelemetry {
        hid_connected: *hid_rx.borrow_and_update(),
        ..DaemonTelemetry::default()
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_telemetry.clone());
    let (events_tx, _) = broadcast::channel(128);
    let (cmd_tx, mut cmd_rx) = mpsc::channel(64);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let ipc_handle = start_ipc_server(
        default_socket_path(),
        cmd_tx,
        telemetry_rx,
        events_tx.clone(),
        shutdown_rx.clone(),
    )
    .await
    .context("failed to start local Unix domain socket IPC server")?;

    let (power_tx, power_rx) = mpsc::channel(16);
    let power_handle = power::spawn_sleep_monitor(system_dbus.clone(), power_tx);
    let mut power_rx_opt = Some(power_rx);

    let (bt_resume_tx, bt_resume_rx) = mpsc::channel(8);
    let bt_monitor_handle = ble::spawn_bt_reconnect_monitor(
        system_dbus.clone(),
        config.device.mac_address.clone(),
        config.network.reconnect_cooldown_secs,
        bt_resume_tx.clone(),
    );
    let mut bt_resume_rx_opt = Some(bt_resume_rx);

    let compositor: Arc<dyn CompositorBackend> = Arc::new(LinuxDesktopBackend::new());
    info!(backend = compositor.name(), "initialized desktop backend");
    let mut local_clipboard_rx_opt = Some(compositor.watch_clipboard());
    let mut clipboard_retry_sleep: Option<Pin<Box<Sleep>>> = None;
    let mut clipboard_retry_attempts: u32 = 0;

    let (files, files_task) = files::spawn_files_manager(
        default_files_socket_path(),
        &config.files,
        events_tx.clone(),
        shutdown_rx.clone(),
    )
    .await
    .context("failed to start FUSE files manager")?;

    let echo_suppressor = Arc::new(EchoSuppressor::default());

    let (continuity, continuity_task) = continuity_worker::spawn_continuity_worker_with_clipboard(
        config.continuity.clone(),
        events_tx.clone(),
        session_dbus.clone(),
        Some(Arc::clone(&compositor)),
        Some(Arc::clone(&echo_suppressor)),
        shutdown_rx.clone(),
    );

    let (file_drop, file_drop_task) = file_drop_worker::spawn_file_drop_worker(
        config.continuity.downloads_dir.clone(),
        events_tx.clone(),
        session_dbus.clone(),
        shutdown_rx.clone(),
    );

    let (lan_event_tx, lan_event_rx) = mpsc::channel(32);
    let (lan_discovery_shutdown_tx, lan_discovery_shutdown_rx) = watch::channel(false);
    let (lan_discovery, lan_discovery_task) = discovery::spawn_lan_discovery_service(
        config.network.discovery_port,
        config.network.tcp_port,
        linux_pubkey_fp.clone(),
        lan_event_tx.clone(),
        lan_discovery_shutdown_rx,
    );
    let mut lan_event_rx_opt = Some(lan_event_rx);

    let mut runtime = DaemonRuntime {
        config,
        identity_key,
        linux_pubkey_fp,
        system_dbus,
        session_dbus,
        compositor,
        echo_suppressor,
        files,
        continuity,
        file_drop,
        lan_discovery,
        lan_discovery_task: Some(lan_discovery_task),
        lan_discovery_shutdown_tx,
        lan_event_tx,
        telemetry: initial_telemetry,
        telemetry_tx,
        events_tx,
        bt_resume_tx,
        bt_monitor_handle,
        hid_rx,
        hid_watch_active: true,
        connect_task: None,
        connect_rx: None,
        connect_force_hotspot: false,
        user_disconnected: false,
        active_ssid: None,
        active_session: None,
        retry_count: 0,
        retry_sleep: None,
        was_active_before_suspend: false,
        last_error: None,
        last_fatal_error_notified: None,
        battery_alerts: BatteryAlertTracker::default(),
    };

    if runtime.config.network.auto_connect_lan
        && runtime.config.network.normalized_connection_mode() != "hotspot"
    {
        runtime.lan_discovery.trigger_probe();
        if runtime.telemetry.state == DaemonLinkState::Idle && !runtime.user_disconnected {
            runtime.start_connect_pipeline(false, None);
        }
    }

    let mut heartbeat_ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat_ticker.tick().await;

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    info!("controidd orchestrator started");

    loop {
        let retry_fut = async {
            match runtime.retry_sleep.as_mut() {
                Some(sleep) => sleep.as_mut().await,
                None => std::future::pending::<()>().await,
            }
        };

        let connect_progress_fut = async {
            match runtime.connect_rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<ConnectOutcome>>().await,
            }
        };

        let (ctrl_rx_opt, session_end_rx_opt) = match runtime.active_session.as_mut() {
            Some(session) => (session.ctrl_rx.as_mut(), Some(&mut session.session_end_rx)),
            None => (None, None),
        };

        let ctrl_frame_fut = async {
            match ctrl_rx_opt {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<Frame>>().await,
            }
        };

        let session_end_fut = async {
            match session_end_rx_opt {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<anyhow::Result<()>>>().await,
            }
        };

        let power_fut = async {
            match power_rx_opt.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<PowerEvent>>().await,
            }
        };

        let bt_resume_fut = async {
            match bt_resume_rx_opt.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<()>>().await,
            }
        };

        let lan_event_fut = async {
            match lan_event_rx_opt.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<DiscoveredLanPeer>>().await,
            }
        };

        let local_clip_fut = async {
            match local_clipboard_rx_opt.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<ClipboardEvent>>().await,
            }
        };

        let clipboard_retry_fut = async {
            match clipboard_retry_sleep.as_mut() {
                Some(sleep) => sleep.as_mut().await,
                None => std::future::pending::<()>().await,
            }
        };

        let hid_rx_opt = runtime.hid_watch_active.then_some(&mut runtime.hid_rx);
        let hid_changed_fut = async {
            match hid_rx_opt {
                Some(rx) => rx.changed().await,
                None => std::future::pending::<Result<(), watch::error::RecvError>>().await,
            }
        };

        tokio::select! {
            biased;

            _ = tokio::signal::ctrl_c() => {
                info!("SIGINT received; shutting down");
                break;
            }
            _ = sigterm.recv() => {
                info!("SIGTERM received; shutting down");
                break;
            }

            maybe_power = power_fut => {
                match maybe_power {
                    Some(PowerEvent::Suspending) => {
                        info!("system suspending; tearing down active connection");
                        runtime.enter_suspended().await;
                    }
                    Some(PowerEvent::Resumed) => {
                        info!("system resumed; re-evaluating link state");
                        runtime.handle_resumed().await;
                    }
                    None => {
                        warn!("power sleep monitor channel closed");
                        power_rx_opt = None;
                    }
                }
            }

            maybe_cmd = cmd_rx.recv() => {
                if let Some(cmd) = maybe_cmd {
                    runtime.handle_command(cmd).await;
                } else {
                    break;
                }
            }

            maybe_outcome = connect_progress_fut => {
                match maybe_outcome {
                    Some(ConnectOutcome::Progress(st)) => {
                        runtime.set_state(st);
                    }
                    Some(ConnectOutcome::MacDiscovered { mac, paired }) => {
                        runtime.update_discovered_mac(mac, paired);
                    }
                    Some(ConnectOutcome::Connected {
                        framed,
                        verified_peer_pubkey,
                        encrypted,
                        transport,
                        active_host,
                    }) => {
                        runtime.connect_task = None;
                        runtime.connect_rx = None;
                        runtime.connect_force_hotspot = false;
                        runtime
                            .install_active_session(
                                *framed,
                                verified_peer_pubkey,
                                encrypted,
                                transport,
                                active_host,
                            )
                            .await;
                    }
                    Some(ConnectOutcome::Failed {
                        message,
                        tethering_code,
                        no_retry,
                    }) => {
                        runtime.connect_task = None;
                        runtime.connect_rx = None;
                        let is_duplicate_error =
                            runtime.last_error.as_deref() == Some(message.as_str());
                        if !is_duplicate_error {
                            if let Some(ref code) = tethering_code {
                                let _ = runtime.events_tx.send(IpcEvent {
                                    event: "error.tethering".to_string(),
                                    data: json!({
                                        "code": code,
                                        "message": message,
                                    }),
                                });
                            }
                            let _ = runtime.events_tx.send(IpcEvent {
                                event: "link.error".to_string(),
                                data: json!({
                                    "code": tethering_code,
                                    "message": message,
                                }),
                            });
                        } else {
                            warn!(error = %message, "suppressing duplicate link.error on repeated failure");
                        }
                        if no_retry {
                            warn!(error = %message, "connection attempt failed without retry");
                            runtime.last_error = Some(message);
                            runtime.retry_count = 0;
                            runtime.retry_sleep = None;
                            runtime.connect_force_hotspot = false;
                            runtime.reset_link_telemetry();
                            runtime.set_state(DaemonLinkState::Idle);
                        } else {
                            let err = anyhow!(message);
                            runtime.schedule_retry_or_exhaust(&err);
                        }
                    }
                    None => {
                        runtime.connect_task = None;
                        runtime.connect_rx = None;
                    }
                }
            }

            _ = retry_fut => {
                runtime.retry_sleep = None;
                if runtime.telemetry.state == DaemonLinkState::Idle && !runtime.user_disconnected {
                    runtime.start_connect_pipeline(runtime.connect_force_hotspot, None);
                }
            }

            maybe_bt = bt_resume_fut => {
                if maybe_bt.is_none() {
                    bt_resume_rx_opt = None;
                } else if !runtime.user_disconnected
                    && runtime.telemetry.state == DaemonLinkState::Idle
                    && runtime.connect_task.is_none()
                    && runtime.active_session.is_none()
                {
                    info!("BT reconnect monitor triggered resume");
                    runtime.retry_count = 0;
                    runtime.start_connect_pipeline(false, None);
                }
            }

            maybe_lan_peer = lan_event_fut => {
                match maybe_lan_peer {
                    Some(peer) => {
                        let can_trigger = runtime.telemetry.state == DaemonLinkState::Idle
                            && runtime.connect_task.is_none()
                            && runtime.active_session.is_none()
                            && (!runtime.user_disconnected || peer.request_connect)
                            && (runtime.retry_sleep.is_none() || peer.request_connect)
                            && runtime.config.network.auto_connect_lan
                            && runtime.config.network.normalized_connection_mode() != "hotspot";
                        let identity_match = peer.paired_fp.as_deref()
                            == Some(runtime.linux_pubkey_fp.as_str())
                            || (peer.paired_fp.is_none() && peer.request_connect);
                        if can_trigger && identity_match {
                            info!(
                                peer_ip = %peer.ip,
                                port = peer.port,
                                request_connect = peer.request_connect,
                                "LAN peer event matched; starting connection pipeline"
                            );
                            runtime.user_disconnected = false;
                            runtime.retry_count = 0;
                            runtime.start_connect_pipeline(false, Some(peer.ip));
                        }
                    }
                    None => {
                        lan_event_rx_opt = None;
                    }
                }
            }

            maybe_end = session_end_fut => {
                let err_opt = match maybe_end {
                    Some(Err(e)) => Some(e),
                    _ => None,
                };
                if let Some(session) = runtime.active_session.take() {
                    session.teardown(false).await;
                }
                runtime.files.set_connected(None).await;
                runtime.continuity.set_connected(None).await;
                runtime.file_drop.set_connected(None).await;
                runtime.battery_alerts.reset();
                let reason = err_opt.unwrap_or_else(|| anyhow!("peer disconnected"));
                runtime.schedule_retry_or_exhaust(&reason);
            }

            maybe_ctrl = ctrl_frame_fut => {
                match maybe_ctrl {
                    Some(frame) => {
                        runtime.handle_ctrl_frame(frame).await;
                    }
                    None => {
                        if let Some(session) = runtime.active_session.as_mut() {
                            session.ctrl_rx = None;
                        }
                    }
                }
            }

            maybe_local_clip = local_clip_fut => {
                match maybe_local_clip {
                    Some(ev) => {
                        if clipboard_retry_attempts > 0 {
                            info!(backend = runtime.compositor.name(), "desktop clipboard watcher reconnected");
                            clipboard_retry_attempts = 0;
                        }
                        if let Some(session) = runtime.active_session.as_ref() {
                            let _ = session.local_clip_tx.try_send(ev);
                        }
                    }
                    None => {
                        local_clipboard_rx_opt = None;
                        clipboard_retry_attempts = clipboard_retry_attempts.saturating_add(1);
                        let delay_secs = match clipboard_retry_attempts {
                            1 => 3,
                            2 => 5,
                            3 => 10,
                            4 => 15,
                            _ => 30,
                        };
                        if clipboard_retry_attempts == 1 {
                            warn!(
                                backend = runtime.compositor.name(),
                                delay_secs,
                                "desktop clipboard watcher exited; scheduling reconnect"
                            );
                        } else {
                            debug!(
                                backend = runtime.compositor.name(),
                                attempt = clipboard_retry_attempts,
                                delay_secs,
                                "desktop clipboard watcher unavailable; retrying"
                            );
                        }
                        clipboard_retry_sleep =
                            Some(Box::pin(tokio::time::sleep(Duration::from_secs(delay_secs))));
                    }
                }
            }

            _ = clipboard_retry_fut => {
                clipboard_retry_sleep = None;
                local_clipboard_rx_opt = Some(runtime.compositor.watch_clipboard());
            }

            res = hid_changed_fut => {
                match res {
                    Ok(()) => {
                        runtime.telemetry.hid_connected = *runtime.hid_rx.borrow_and_update();
                        runtime.publish_telemetry();
                    }
                    Err(_) => {
                        runtime.hid_watch_active = false;
                    }
                }
            }

            _ = heartbeat_ticker.tick() => {
                let now = Instant::now();
                let mut dead_reason: Option<anyhow::Error> = None;

                if let Some(session) = runtime.active_session.as_mut() {
                    if let Some(pending) = session.pending_stream.as_ref()
                        && now >= pending.deadline
                        && let Some(expired) = session.pending_stream.take()
                    {
                        let _ = expired.reply.send(Err(CommandError::new(
                            5004,
                            "timed out waiting for STREAM_ACK",
                        )));
                    }

                    if now.duration_since(session.last_ctrl_rx) >= HEARTBEAT_DEAD_TIMEOUT {
                        dead_reason = Some(anyhow!("heartbeat watchdog timeout"));
                    } else {
                        let ping = ControlMessage::Heartbeat {
                            is_pong: false,
                            timestamp_ms: current_timestamp_ms(),
                        };
                        let _ = session
                            .sender
                            .try_send_high(Frame::ctrl_urgent(ping.encode()));
                    }
                }

                if let Some(reason) = dead_reason {
                    warn!(error = %reason, "active session stalled; reconnecting");
                    if let Some(session) = runtime.active_session.take() {
                        session.teardown(true).await;
                    }
                    runtime.files.set_connected(None).await;
                    runtime.continuity.set_connected(None).await;
                    runtime.file_drop.set_connected(None).await;
                    runtime.battery_alerts.reset();
                    runtime.schedule_retry_or_exhaust(&reason);
                }
            }
        }
    }

    runtime.cancel_connect_and_backoff();
    if let Some(session) = runtime.active_session.take() {
        session.teardown(true).await;
    }
    runtime.files.set_connected(None).await;
    runtime.continuity.set_connected(None).await;
    runtime.file_drop.set_connected(None).await;
    let _ = runtime.lan_discovery_shutdown_tx.send(true);
    let _ = shutdown_tx.send(true);
    power_handle.abort();
    runtime.bt_monitor_handle.abort();
    if let Some(mut task) = runtime.lan_discovery_task.take()
        && tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
    {
        task.abort();
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), ipc_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), files_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), continuity_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), file_drop_task).await;
    let _ = purge_stale_spool_files().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_follows_exponential_schedule_with_bounded_jitter() {
        for (attempt, base_ms) in [(1u32, 2000u64), (2, 4000), (3, 8000), (4, 16000)] {
            let d = compute_backoff_delay(attempt);
            let ms = d.as_millis() as u64;
            assert!(ms >= base_ms, "attempt {attempt}: {ms} < {base_ms}");
            assert!(
                ms <= base_ms + base_ms / 5,
                "attempt {attempt}: {ms} exceeded jitter bound"
            );
        }
    }

    #[test]
    fn codec_mime_selection() {
        assert_eq!(codec_from_mime("video/avc"), CODEC_H264);
        assert_eq!(codec_from_mime("video/hevc"), CODEC_H265);
        assert_eq!(codec_from_mime("video/h265"), CODEC_H265);
    }

    #[test]
    fn lan_candidates_prioritize_priority_host_then_paired_peers_then_direct_host_deduped() {
        let linux_fp = "0123456789abcdef0123456789abcdef";
        let peers = vec![
            DiscoveredLanPeer {
                ip: "192.168.1.30".to_string(),
                port: 55777,
                device_name: Some("Unpaired".to_string()),
                paired_fp: None,
                hotspot_active: false,
                hotspot_ssid: None,
                request_connect: false,
                last_seen_ms: 2000,
            },
            DiscoveredLanPeer {
                ip: "192.168.1.20".to_string(),
                port: 55779,
                device_name: Some("Paired".to_string()),
                paired_fp: Some(linux_fp.to_string()),
                hotspot_active: false,
                hotspot_ssid: None,
                request_connect: false,
                last_seen_ms: 1000,
            },
            DiscoveredLanPeer {
                ip: "192.168.1.10".to_string(),
                port: 55780,
                device_name: Some("Priority".to_string()),
                paired_fp: None,
                hotspot_active: false,
                hotspot_ssid: None,
                request_connect: true,
                last_seen_ms: 500,
            },
        ];

        let candidates = build_lan_candidates(
            Some("192.168.1.10"),
            &peers,
            "192.168.1.20",
            55777,
            linux_fp,
        );
        assert_eq!(
            candidates,
            vec![
                ("192.168.1.10".to_string(), 55780),
                ("192.168.1.20".to_string(), 55779),
                ("192.168.1.30".to_string(), 55777),
            ]
        );

        let with_new_direct = build_lan_candidates(None, &peers, "192.168.1.99", 55777, linux_fp);
        assert_eq!(
            with_new_direct,
            vec![
                ("192.168.1.20".to_string(), 55779),
                ("192.168.1.30".to_string(), 55777),
                ("192.168.1.10".to_string(), 55780),
                ("192.168.1.99".to_string(), 55777),
            ]
        );
    }

    #[test]
    fn gateway_candidates_and_effective_ssid_deduplicate_and_fallback() {
        let gws = build_gateway_candidates(Some(" 192.168.149.1 "), Some("192.168.149.1"), "192.168.43.1");
        assert_eq!(gws, vec!["192.168.149.1", "192.168.43.1"]);

        let info = ble::PeerNetworkInfo {
            ssid: "  PixelAP ".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_effective_hotspot_ssid(Some(&info), "Fallback"), "PixelAP");
        assert_eq!(resolve_effective_hotspot_ssid(None, " Fallback "), "Fallback");
    }

    #[tokio::test]
    async fn l7_rejected_produces_fatal_no_retry_and_success_connects() {
        use futures::SinkExt;
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!(
            "controid-main-l7-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let key = IdentityKeyPair::load_or_generate(&dir.join("id.pkcs8")).unwrap();
        let (tx, _rx) = mpsc::channel(8);

        // Case 1: Rejected -> FatalReject
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(sock, ProtocolCodec::new());
            let challenge = ControlMessage::AuthChallenge { nonce: [0x55; 32] };
            framed
                .send(Frame::ctrl_urgent(challenge.encode()))
                .await
                .unwrap();
            let _resp = framed.next().await;
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthResult { ok: false }.encode(),
                ))
                .await
                .unwrap();
        });

        let res = try_tcp_and_l7(
            "127.0.0.1",
            port,
            Duration::from_secs(2),
            false,
            &key,
            None,
            false,
            &tx,
        )
        .await;
        server.await.unwrap();
        assert!(matches!(res, TcpL7Result::FatalReject { .. }));

        // Case 2: Legacy v1 peer accepted when require_encryption = false -> Connected { encrypted: false }
        let listener2 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let peer_pub = [0x22u8; 32];
        let server2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            let mut framed = Framed::new(sock, ProtocolCodec::new());
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthChallenge { nonce: [0x11; 32] }.encode(),
                ))
                .await
                .unwrap();
            let _resp = framed.next().await;
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthResponse {
                        pubkey: peer_pub,
                        signature: [0x33; 64],
                    }
                    .encode(),
                ))
                .await
                .unwrap();
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthResult { ok: true }.encode(),
                ))
                .await
                .unwrap();
        });

        let res2 = try_tcp_and_l7(
            "127.0.0.1",
            port2,
            Duration::from_secs(2),
            false,
            &key,
            None,
            false,
            &tx,
        )
        .await;
        server2.await.unwrap();
        match res2 {
            TcpL7Result::Connected {
                verified_peer_pubkey,
                encrypted,
                ..
            } => {
                assert_eq!(verified_peer_pubkey, Some(peer_pub));
                assert!(!encrypted);
            }
            _ => panic!("expected Connected"),
        }

        // Case 3: Legacy v1 peer when require_encryption = true -> FatalReject (EncryptionRequired)
        let listener3 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port3 = listener3.local_addr().unwrap().port();
        let server3 = tokio::spawn(async move {
            let (sock, _) = listener3.accept().await.unwrap();
            let mut framed = Framed::new(sock, ProtocolCodec::new());
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthChallenge { nonce: [0x77; 32] }.encode(),
                ))
                .await
                .unwrap();
        });

        let res3 = try_tcp_and_l7(
            "127.0.0.1",
            port3,
            Duration::from_secs(2),
            false,
            &key,
            None,
            true,
            &tx,
        )
        .await;
        server3.await.unwrap();
        match res3 {
            TcpL7Result::FatalReject { message } => {
                assert!(message.contains("require_encryption"));
            }
            _ => panic!("expected FatalReject for v1 peer when require_encryption=true"),
        }

        async fn run_mock_v2_tcp_server(
            listener: TcpListener,
            srv_key: IdentityKeyPair,
            tamper_sig: bool,
        ) {
            use core_protocol::{
                EphemeralKeyPair, ServerAuthProof, SessionKeys, compute_transcript_full,
                random_bytes_32, server_auth_sign_payload,
            };
            let (sock, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(sock, ProtocolCodec::new());
            let srv_nonce = random_bytes_32().unwrap();
            let srv_eph = EphemeralKeyPair::generate().unwrap();
            let srv_eph_pub = srv_eph.public_key_bytes();
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthServerHello {
                        server_nonce: srv_nonce,
                        server_ephemeral_pubkey: srv_eph_pub,
                    }
                    .encode(),
                ))
                .await
                .unwrap();
            let finish = framed.next().await.unwrap().unwrap();
            let ControlMessage::AuthClientFinish {
                client_nonce,
                client_ephemeral_pubkey,
                client_pubkey,
                ..
            } = ControlMessage::decode(&finish.payload).unwrap()
            else {
                panic!("expected AuthClientFinish");
            };
            let srv_pub = srv_key.public_key_bytes();
            let tf = compute_transcript_full(
                &srv_nonce,
                &srv_eph_pub,
                &client_nonce,
                &client_ephemeral_pubkey,
                &client_pubkey,
                &srv_pub,
            );
            let mut sig = srv_key.sign(&server_auth_sign_payload(&tf));
            if tamper_sig {
                sig[0] ^= 0xFF;
            }
            let shared = srv_eph.agree(&client_ephemeral_pubkey).unwrap();
            let keys = SessionKeys::derive(&shared, &tf).unwrap();
            framed
                .send(Frame::ctrl_urgent(
                    ControlMessage::AuthServerFinish {
                        accepted: Some(ServerAuthProof {
                            server_pubkey: srv_pub,
                            server_signature: sig,
                            server_verify_mac: keys.server_verify_mac,
                        }),
                    }
                    .encode(),
                ))
                .await
                .unwrap();
        }

        // Case 4: v2 peer with invalid server signature -> FatalReject (InvalidServerSignature)
        let listener4 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port4 = listener4.local_addr().unwrap().port();
        let (srv_key4, _) = IdentityKeyPair::generate().unwrap();
        let server4 = tokio::spawn(run_mock_v2_tcp_server(listener4, srv_key4, true));

        let res4 = try_tcp_and_l7(
            "127.0.0.1",
            port4,
            Duration::from_secs(2),
            false,
            &key,
            None,
            true,
            &tx,
        )
        .await;
        server4.await.unwrap();
        assert!(matches!(res4, TcpL7Result::FatalReject { .. }));

        // Case 5: v2 peer valid mutual auth -> Connected { encrypted: true }
        let listener5 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port5 = listener5.local_addr().unwrap().port();
        let (srv_key5, _) = IdentityKeyPair::generate().unwrap();
        let srv_pub5 = srv_key5.public_key_bytes();
        let server5 = tokio::spawn(run_mock_v2_tcp_server(listener5, srv_key5, false));

        let res5 = try_tcp_and_l7(
            "127.0.0.1",
            port5,
            Duration::from_secs(2),
            false,
            &key,
            Some(srv_pub5),
            true,
            &tx,
        )
        .await;
        server5.await.unwrap();
        match res5 {
            TcpL7Result::Connected {
                framed,
                verified_peer_pubkey,
                encrypted,
            } => {
                assert_eq!(verified_peer_pubkey, Some(srv_pub5));
                assert!(encrypted);
                assert!(framed.codec().is_encrypted());
            }
            _ => panic!("expected encrypted Connected"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn annexb_sync_nal_offset_detects_h264_and_h265_sync_units() {
        // H.264 4-byte start codes: IDR (5), SPS (7), PPS (8) vs P-frame (1)
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88], CODEC_H264),
            Some(0)
        );
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42], CODEC_H264),
            Some(0)
        );
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xCE], CODEC_H264),
            Some(0)
        );
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A], CODEC_H264),
            None
        );

        // H.264 3-byte start codes + leading P-frame followed by SPS/IDR
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x01, 0x67, 0x42], CODEC_H264),
            Some(0)
        );
        let h264_mixed = [
            0x00, 0x00, 0x01, 0x41, 0x11, 0x22, // P-frame
            0x00, 0x00, 0x00, 0x01, 0x65, 0x33, // IDR at offset 6
        ];
        assert_eq!(find_annexb_sync_nal_offset(&h264_mixed, CODEC_H264), Some(6));

        // H.265 4-byte & 3-byte start codes: IDR_W_RADL (19), IDR_N_LP (20), CRA (21), VPS (32), SPS (33), PPS (34) vs non-IDR (1)
        for nal_type in [19u8, 20, 21, 32, 33, 34] {
            let nal_hdr = nal_type << 1;
            assert_eq!(
                find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, nal_hdr, 0x01], CODEC_H265),
                Some(0),
                "H.265 4-byte sync nal_type={nal_type}"
            );
            assert_eq!(
                find_annexb_sync_nal_offset(&[0x00, 0x00, 0x01, nal_hdr, 0x01], CODEC_H265),
                Some(0),
                "H.265 3-byte sync nal_type={nal_type}"
            );
        }
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 1 << 1, 0x01], CODEC_H265),
            None
        );
        let h265_mixed = [
            0x00, 0x00, 0x00, 0x01, 1 << 1, 0xAA, // non-IDR TRAIL_R
            0x00, 0x00, 0x01, 32 << 1, 0x01, // VPS (3-byte) at offset 6
        ];
        assert_eq!(find_annexb_sync_nal_offset(&h265_mixed, CODEC_H265), Some(6));

        // Truncated/empty/unknown codec edge cases
        assert_eq!(find_annexb_sync_nal_offset(&[], CODEC_H264), None);
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01], CODEC_H264),
            None
        );
        assert_eq!(
            find_annexb_sync_nal_offset(&[0x00, 0x00, 0x00, 0x01, 0x65], 0x99),
            None
        );
    }

    #[test]
    fn lan_failure_message_classifies_tailscale_vpn_ble_and_default() {
        let ts_msg = format_lan_failure_message(
            Some(("192.168.1.45", "tailscale0")),
            Some(("192.168.1.45", 55777)),
            false,
            Some("timed out"),
        );
        assert!(ts_msg.contains("192.168.1.45"));
        assert!(ts_msg.contains("tailscale0"));
        assert!(ts_msg.contains("exit-node-allow-lan-access=true"));

        let wg_msg = format_lan_failure_message(
            Some(("10.0.0.8", "wg0")),
            None,
            false,
            None,
        );
        assert!(wg_msg.contains("10.0.0.8"));
        assert!(wg_msg.contains("wg0"));
        assert!(wg_msg.contains("VPN"));

        let ble_msg = format_lan_failure_message(
            None,
            Some(("192.168.1.88", 55777)),
            false,
            Some("Connection refused"),
        );
        assert!(ble_msg.contains("192.168.1.88:55777"));
        assert!(ble_msg.contains("Connection refused"));
        assert!(ble_msg.contains("auto_hotspot"));

        let default_msg = format_lan_failure_message(None, None, false, None);
        assert!(default_msg.contains("hotspot automático desactivado"));
    }

    #[test]
    fn chunk_utf8_max_bytes_preserves_multibyte_boundaries() {
        let s = "a🚀b🚀c";
        let chunks = chunk_utf8_max_bytes(s, 4);
        assert_eq!(chunks.concat(), s);
        assert!(chunks.iter().all(|c| c.len() <= 4));
        assert!(chunk_utf8_max_bytes("", 1024).is_empty());
    }

    #[test]
    fn battery_alert_tracker_hysteresis_and_reset() {
        let mut tracker = BatteryAlertTracker::default();

        assert_eq!(tracker.evaluate(50, false), None);
        assert_eq!(tracker.evaluate(15, false), Some(BatteryAlert::Low { pct: 15 }));
        // Fluctuation within hysteresis band [15, 20) does not re-trigger
        assert_eq!(tracker.evaluate(14, false), None);
        assert_eq!(tracker.evaluate(17, false), None);
        assert_eq!(tracker.evaluate(13, false), None);
        // Reaching >= 20 re-arms low battery alert
        assert_eq!(tracker.evaluate(20, true), None);
        assert_eq!(tracker.evaluate(12, true), None);
        assert_eq!(tracker.evaluate(12, false), Some(BatteryAlert::Low { pct: 12 }));

        // Full charge hysteresis band (95, 100]
        assert_eq!(tracker.evaluate(100, true), Some(BatteryAlert::Full { pct: 100 }));
        assert_eq!(tracker.evaluate(99, true), None);
        assert_eq!(tracker.evaluate(100, true), None);
        assert_eq!(tracker.evaluate(95, false), None);
        assert_eq!(tracker.evaluate(100, true), Some(BatteryAlert::Full { pct: 100 }));

        // Disconnect reset clears both flags cleanly
        tracker.reset();
        assert_eq!(tracker.evaluate(10, false), Some(BatteryAlert::Low { pct: 10 }));
        assert_eq!(tracker.evaluate(100, true), Some(BatteryAlert::Full { pct: 100 }));
    }
}

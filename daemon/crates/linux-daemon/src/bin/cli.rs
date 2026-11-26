use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use linux_daemon::{ble, config::{AppConfig, expand_tilde}, discovery, ipc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Parser)]
#[command(name = "controid", about = "Controid Linux-Android CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Discover nearby Controid BLE devices and save config.toml
    Pair {
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// Trigger connection (LAN or Android hotspot depending on config)
    Connect,
    /// Disconnect active session (pass --hotspot-off to also disable Android hotspot via BLE)
    Disconnect {
        #[arg(long)]
        hotspot_off: bool,
    },
    /// Query current link and device telemetry status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stream NDJSON telemetry events (Waybar mode by default)
    Events {
        /// Output raw daemon NDJSON events instead of Waybar JSON objects
        #[arg(long, conflicts_with = "waybar")]
        raw: bool,
        /// Output Waybar custom module NDJSON objects (default)
        #[arg(long)]
        waybar: bool,
    },
    /// Control Android Wi-Fi hotspot (on | off)
    Hotspot {
        #[arg(value_parser = ["on", "off"])]
        action: String,
    },
    /// Control Android screen streaming and remote navigation keys
    Screen {
        #[command(subcommand)]
        command: ScreenCommands,
    },
    /// Mount, unmount, or inspect Android FUSE storage
    Files {
        #[command(subcommand)]
        command: FilesCommands,
    },
    /// Clipboard operations
    Clipboard {
        #[command(subcommand)]
        command: ClipboardCommands,
    },
    /// Open a URL on the paired Android device (Handoff)
    Open {
        url: String,
        #[arg(long)]
        title: Option<String>,
    },
    /// Ring or stop ringing the paired Android phone
    FindPhone {
        #[arg(long)]
        stop: bool,
        #[arg(long, default_value_t = 15)]
        duration: u16,
    },
    /// Inspect and interact with mirrored Android notifications
    Notify {
        #[command(subcommand)]
        command: NotifyCommands,
    },
    /// Control media playback and volume on Android
    Media {
        #[arg(value_parser = [
            "play-pause",
            "play_pause",
            "next",
            "prev",
            "volume-up",
            "volume_up",
            "volume-down",
            "volume_down",
            "mute",
        ])]
        action: String,
    },
    /// Send one or more files to the paired Android device
    Send {
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Type UTF-8 text on the paired Android device via remote input
    Type { text: String },
    /// Open or toggle the Universal Control (PC -> Phone) HUD
    Control {
        #[arg(long)]
        toggle: bool,
    },
}

#[derive(Subcommand)]
enum NotifyCommands {
    /// List active mirrored Android notifications
    List {
        #[arg(long)]
        json: bool,
    },
    /// Dismiss a notification on Android
    Dismiss { key: String },
    /// Reply inline to a notification on Android
    Reply { key: String, text: String },
    /// Trigger a notification action button on Android
    Action { key: String, action_id: String },
}

#[derive(Subcommand)]
enum ScreenCommands {
    /// Start screen mirror stream
    Start {
        #[arg(long)]
        max_fps: Option<u16>,
        #[arg(long)]
        bitrate_mbps: Option<u8>,
    },
    /// Stop active screen mirror stream
    Stop,
    /// Send a remote Android key (back, home, recents, power)
    Key {
        #[arg(value_parser = ["back", "home", "recents", "power"])]
        key: String,
    },
}

#[derive(Subcommand)]
enum FilesCommands {
    /// Mount Android storage via FUSE
    Mount {
        #[arg(long)]
        mount_point: Option<String>,
    },
    /// Unmount Android FUSE storage
    Unmount,
    /// Query FUSE storage mount status
    Status,
}

#[derive(Subcommand)]
enum ClipboardCommands {
    /// Send text to the paired Android device clipboard
    Send {
        text: String,
        #[arg(long, default_value = "text/plain")]
        mime: String,
    },
}

#[derive(Debug, Serialize)]
struct ClientIpcRequest {
    id: u64,
    method: String,
    params: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ClientIpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Deserialize)]
struct ClientIpcResponse {
    id: u64,
    result: Option<serde_json::Value>,
    error: Option<ClientIpcError>,
}

#[derive(Debug, Deserialize)]
struct ClientIpcEvent {
    event: String,
    data: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
struct WaybarState {
    link_state: String,
    ssid: Option<String>,
    battery: Option<u8>,
    charging: bool,
    tethering: bool,
    hid_connected: bool,
    stream_active: bool,
    stream_resolution: Option<(u64, u64)>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct WaybarOutput {
    text: String,
    alt: String,
    tooltip: String,
    class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    percentage: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

impl WaybarState {
    fn from_status(val: &serde_json::Value) -> Self {
        let mut st = Self::default();
        st.apply_status(val);
        st
    }

    fn apply_status(&mut self, val: &serde_json::Value) {
        if let Some(s) = val.get("state").and_then(|v| v.as_str()) {
            self.link_state = s.to_owned();
        }
        if let Some(b) = val.get("battery").and_then(|v| v.as_u64()) {
            self.battery = u8::try_from(b).ok();
        }
        if let Some(c) = val.get("charging").and_then(|v| v.as_bool()) {
            self.charging = c;
        }
        if let Some(t) = val.get("tethering").and_then(|v| v.as_bool()) {
            self.tethering = t;
        }
        if let Some(h) = val.get("hid_connected").and_then(|v| v.as_bool()) {
            self.hid_connected = h;
        }
    }

    fn apply_event(&mut self, ev: &ClientIpcEvent) {
        match ev.event.as_str() {
            "link.state_changed" => {
                if let Some(s) = ev.data.get("state").and_then(|v| v.as_str()) {
                    self.link_state = s.to_owned();
                    if s == "connected" {
                        self.last_error = None;
                    }
                }
                if let Some(ssid) = ev.data.get("ssid").and_then(|v| v.as_str())
                    && !ssid.is_empty()
                {
                    self.ssid = Some(ssid.to_owned());
                }
            }
            "error.tethering" => {
                let code = ev
                    .data
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("err");
                let msg = ev
                    .data
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Tethering error");
                self.last_error = Some(format!("{code}: {msg}"));
            }
            "stream.state" => {
                if let Some(active) = ev.data.get("active").and_then(|v| v.as_bool()) {
                    self.stream_active = active;
                }
                if let (Some(w), Some(h)) = (
                    ev.data.get("width").and_then(|v| v.as_u64()),
                    ev.data.get("height").and_then(|v| v.as_u64()),
                ) {
                    self.stream_resolution = Some((w, h));
                }
            }
            "device.status" => {
                self.apply_status(&ev.data);
            }
            _ => {}
        }
    }

    fn to_waybar(&self, ev: Option<&ClientIpcEvent>) -> WaybarOutput {
        let state = if self.link_state.is_empty() {
            "idle"
        } else {
            self.link_state.as_str()
        };

        let class = if self.last_error.is_some() && state != "connected" {
            "error".to_owned()
        } else {
            state.to_owned()
        };

        let mut text = match state {
            "connected" => match self.battery {
                Some(pct) if self.charging => format!("Android {pct}%+"),
                Some(pct) => format!("Android {pct}%"),
                None => "Android Connected".to_owned(),
            },
            "connecting_ble" => "Android (BLE)".to_owned(),
            "connecting_wifi" => "Android (Wi-Fi)".to_owned(),
            "authenticating" => "Android (Auth)".to_owned(),
            "suspended" => "Android (Suspended)".to_owned(),
            _ if self.last_error.is_some() => "Android (Error)".to_owned(),
            _ => "Android (Idle)".to_owned(),
        };
        if self.stream_active {
            text.push_str(" [Stream]");
        }

        let mut tip_lines = vec![format!("State: {state}")];
        if let Some(ssid) = &self.ssid {
            tip_lines.push(format!("SSID: {ssid}"));
        }
        if let Some(pct) = self.battery {
            tip_lines.push(format!(
                "Battery: {pct}%{}",
                if self.charging { " (charging)" } else { "" }
            ));
        }
        tip_lines.push(format!(
            "Tethering: {} | HID: {}",
            if self.tethering { "on" } else { "off" },
            if self.hid_connected { "on" } else { "off" }
        ));
        if self.stream_active {
            if let Some((w, h)) = self.stream_resolution {
                tip_lines.push(format!("Screen stream: active ({w}x{h})"));
            } else {
                tip_lines.push("Screen stream: active".to_owned());
            }
        }
        if let Some(err) = &self.last_error {
            tip_lines.push(format!("Error: {err}"));
        }

        WaybarOutput {
            text,
            alt: state.to_owned(),
            tooltip: tip_lines.join("\n"),
            class,
            percentage: self.battery,
            event: ev.map(|e| e.event.clone()),
            data: ev.map(|e| e.data.clone()),
        }
    }
}

async fn read_bounded_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    timeout: Duration,
) -> Result<String> {
    let mut line = String::new();
    let n = tokio::time::timeout(timeout, reader.read_line(&mut line))
        .await
        .context("timed out waiting for daemon IPC response")?
        .context("failed reading daemon IPC response")?;
    if n == 0 {
        bail!("daemon closed IPC connection unexpectedly");
    }
    if line.len() > ipc::MAX_IPC_LINE_BYTES {
        bail!("IPC line exceeded maximum {} bytes", ipc::MAX_IPC_LINE_BYTES);
    }
    Ok(line)
}

async fn ipc_call(
    method: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<Option<serde_json::Value>> {
    let sock_path = ipc::default_socket_path();
    let stream = UnixStream::connect(&sock_path).await.with_context(|| {
        format!(
            "failed to connect to controidd socket at {}",
            sock_path.display()
        )
    })?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let req = ClientIpcRequest {
        id: 1,
        method: method.to_owned(),
        params,
    };
    let mut payload = serde_json::to_string(&req)?;
    payload.push('\n');
    write_half
        .write_all(payload.as_bytes())
        .await
        .context("failed sending IPC request")?;
    write_half.flush().await?;

    let line = read_bounded_line(&mut reader, timeout).await?;
    let resp: ClientIpcResponse =
        serde_json::from_str(line.trim_end()).context("invalid JSON response from daemon")?;
    if resp.id != 1 {
        bail!("unexpected IPC response id {}", resp.id);
    }
    if let Some(err) = resp.error {
        bail!("daemon error ({}): {}", err.code, err.message);
    }
    Ok(resp.result)
}

fn load_config_or_default() -> AppConfig {
    let path = AppConfig::config_path();
    match fs::read_to_string(&path) {
        Ok(raw) => toml::from_str(&raw).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

fn save_config(cfg: &AppConfig) -> Result<()> {
    let path = AppConfig::config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = toml::to_string_pretty(cfg)?;
    fs::write(&path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn parse_discovered_devices(val: &serde_json::Value) -> Vec<(String, Option<String>, bool)> {
    let list = if let Some(arr) = val.get("devices").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = val.as_array() {
        arr
    } else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in list {
        if let Some(obj) = item.as_object() {
            let mac = obj
                .get("mac_address")
                .or_else(|| obj.get("mac"))
                .or_else(|| obj.get("address"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            let alias = obj
                .get("alias")
                .or_else(|| obj.get("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let paired = obj.get("paired").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(m) = mac {
                out.push((m, alias, paired));
            }
        } else if let Some(pair) = item.as_array()
            && let Some(mac) = pair.first().and_then(|v| v.as_str())
        {
            let alias = pair
                .get(1)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let paired = pair.get(2).and_then(|v| v.as_bool()).unwrap_or(false);
            out.push((mac.to_owned(), alias, paired));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscoveredLanEntry {
    ip: String,
    port: u16,
    name: Option<String>,
    paired: bool,
}

fn parse_discovered_lan_devices(val: &serde_json::Value) -> Vec<DiscoveredLanEntry> {
    let list = if let Some(arr) = val.get("devices").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = val.as_array() {
        arr
    } else {
        return Vec::new();
    };

    let mut seen_ips = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(ip) = obj
            .get("ip")
            .or_else(|| obj.get("host"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen_ips.insert(ip.to_string()) {
            continue;
        }
        let port = obj
            .get("port")
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .unwrap_or(55777);
        let name = obj
            .get("name")
            .or_else(|| obj.get("device_name"))
            .or_else(|| obj.get("hostname"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let paired = obj.get("paired").and_then(|v| v.as_bool()).unwrap_or(false);
        out.push(DiscoveredLanEntry {
            ip: ip.to_string(),
            port,
            name,
            paired,
        });
    }
    out
}

async fn discover_lan_direct(cfg: &AppConfig, timeout_secs: u64) -> Vec<DiscoveredLanEntry> {
    let linux_fp = AppConfig::load_or_generate_identity_key()
        .map(|k| discovery::pubkey_fingerprint_hex(&k.public_key_bytes()))
        .unwrap_or_default();
    let disc_port = if cfg.network.discovery_port == 0 {
        discovery::DEFAULT_DISCOVERY_PORT
    } else {
        cfg.network.discovery_port
    };
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (handle, join) = discovery::spawn_lan_discovery_service(
        disc_port,
        cfg.network.tcp_port,
        linux_fp.clone(),
        event_tx,
        shutdown_rx,
    );
    let peers = handle.probe_once(Duration::from_secs(timeout_secs)).await;
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(1), join).await;

    let mut entries: Vec<DiscoveredLanEntry> = peers
        .into_iter()
        .map(|p| DiscoveredLanEntry {
            ip: p.ip,
            port: p.port,
            name: p.device_name,
            paired: !linux_fp.is_empty() && p.paired_fp.as_deref() == Some(linux_fp.as_str()),
        })
        .collect();
    entries.sort_by(|a, b| b.paired.cmp(&a.paired).then_with(|| a.ip.cmp(&b.ip)));
    entries
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(input.trim().to_owned())
}

fn prompt_optional_selection(len: usize, label: &str, allow_skip: bool) -> Result<Option<usize>> {
    loop {
        let prompt = if len == 1 && !allow_skip {
            format!("Select {label} [1]: ")
        } else if len == 1 && allow_skip {
            format!("Select {label} [1] (or 0 to skip): ")
        } else if allow_skip {
            format!("Select {label} [1-{len}] (or 0 to skip): ")
        } else {
            format!("Select {label} [1-{len}]: ")
        };
        let raw = prompt_line(&prompt)?;
        if raw.is_empty() && len == 1 {
            return Ok(Some(0));
        }
        if allow_skip && (raw == "0" || raw.eq_ignore_ascii_case("s") || raw.eq_ignore_ascii_case("skip")) {
            return Ok(None);
        }
        if let Ok(n) = raw.parse::<usize>()
            && (1..=len).contains(&n)
        {
            return Ok(Some(n - 1));
        }
        println!("Invalid selection.");
    }
}

async fn run_pair(timeout_secs: u64) -> Result<()> {
    let mut cfg = load_config_or_default();
    let lan_timeout = timeout_secs.clamp(1, 15);
    println!(
        "Scanning for Controid BLE ({}s) and LAN ({}s) devices...",
        timeout_secs, lan_timeout
    );

    let service_uuid = cfg.device.service_uuid.clone();
    let ble_fut = async {
        match ipc_call(
            "pair.discover",
            json!({ "timeout_secs": timeout_secs }),
            Duration::from_secs(timeout_secs + 5),
        )
        .await
        {
            Ok(Some(val)) => Ok(parse_discovered_devices(&val)),
            Ok(None) => Ok(Vec::new()),
            Err(_) => {
                let sys_conn = zbus::Connection::system()
                    .await
                    .context("failed to connect to system D-Bus for BLE discovery")?;
                let list = ble::discover_controid_devices(&sys_conn, &service_uuid, timeout_secs)
                    .await?;
                Ok(list.into_iter().map(|d| (d.mac, d.name, d.paired)).collect())
            }
        }
    };

    let lan_fut = async {
        match ipc_call(
            "lan.discover",
            json!({ "timeout_secs": lan_timeout }),
            Duration::from_secs(lan_timeout + 3),
        )
        .await
        {
            Ok(Some(val)) => parse_discovered_lan_devices(&val),
            Ok(None) => Vec::new(),
            Err(_) => discover_lan_direct(&cfg, lan_timeout).await,
        }
    };

    let (ble_res, lan_devices) = tokio::join!(ble_fut, lan_fut);
    let ble_devices = match ble_res {
        Ok(list) => list,
        Err(err) => {
            if lan_devices.is_empty() {
                return Err(err);
            }
            eprintln!("Warning: BLE discovery unavailable ({err}); continuing with LAN discovery.");
            Vec::new()
        }
    };

    if ble_devices.is_empty() && lan_devices.is_empty() {
        bail!(
            "no Controid BLE devices ({}) or LAN peers found",
            cfg.device.service_uuid
        );
    }

    let mut selected_ble: Option<(String, Option<String>)> = None;
    if !ble_devices.is_empty() {
        println!("Discovered BLE devices:");
        for (idx, (mac, alias, paired)) in ble_devices.iter().enumerate() {
            let name = alias.as_deref().unwrap_or("(unnamed)");
            let badge = if *paired { " [paired]" } else { "" };
            println!("  {}. {}  {}{}", idx + 1, mac, name, badge);
        }
        if let Some(idx) =
            prompt_optional_selection(ble_devices.len(), "BLE device", !lan_devices.is_empty())?
        {
            let (mac, alias, _paired) = &ble_devices[idx];
            cfg.device.mac_address = mac.clone();
            selected_ble = Some((mac.clone(), alias.clone()));
        }
    }

    let mut selected_lan: Option<DiscoveredLanEntry> = None;
    if !lan_devices.is_empty() {
        println!("Discovered LAN devices:");
        for (idx, peer) in lan_devices.iter().enumerate() {
            let name = peer.name.as_deref().unwrap_or("(unnamed)");
            let badge = if peer.paired { " [paired]" } else { "" };
            println!(
                "  {}. {}:{}  {}{}",
                idx + 1,
                peer.ip,
                peer.port,
                name,
                badge
            );
        }
        if let Some(idx) =
            prompt_optional_selection(lan_devices.len(), "LAN device", !ble_devices.is_empty())?
        {
            let chosen = lan_devices[idx].clone();
            cfg.network.direct_host = chosen.ip.clone();
            selected_lan = Some(chosen);
        }
    }

    let existing_ssid = cfg.device.hotspot_ssid.clone();
    let ssid_prompt = if existing_ssid.is_empty() {
        "Enter Android hotspot SSID (press Enter to skip for LAN-only): ".to_owned()
    } else {
        format!("Enter Android hotspot SSID [{existing_ssid}]: ")
    };
    let raw_ssid = prompt_line(&ssid_prompt)?;
    let ssid = if raw_ssid.is_empty() {
        existing_ssid
    } else {
        raw_ssid
    };
    cfg.device.hotspot_ssid = ssid.clone();

    let patch = json!({
        "device": {
            "mac_address": cfg.device.mac_address,
            "hotspot_ssid": cfg.device.hotspot_ssid,
        },
        "network": {
            "direct_host": cfg.network.direct_host,
        }
    });
    let live_applied = match ipc_call("config.set", patch, Duration::from_secs(5)).await {
        Ok(_) => true,
        Err(_) => {
            save_config(&cfg)?;
            false
        }
    };

    println!(
        "Configured BLE={}, LAN={}, SSID='{}' ({}) -> {}",
        selected_ble
            .as_ref()
            .map(|(m, a)| format!("{} ({})", m, a.as_deref().unwrap_or("unnamed")))
            .unwrap_or_else(|| if cfg.device.mac_address.is_empty() {
                "none".to_string()
            } else {
                cfg.device.mac_address.clone()
            }),
        selected_lan
            .as_ref()
            .map(|p| format!("{}:{}", p.ip, p.port))
            .unwrap_or_else(|| if cfg.network.direct_host.is_empty() {
                "none".to_string()
            } else {
                cfg.network.direct_host.clone()
            }),
        ssid,
        if live_applied {
            "applied live to running daemon"
        } else {
            "saved offline"
        },
        AppConfig::config_path().display()
    );
    Ok(())
}

fn format_status_lines(result: &serde_json::Value) -> Vec<String> {
    let state = result
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let transport = result
        .get("transport")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let peer_ip = result
        .get("peer_ip")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let encrypted = result.get("encrypted").and_then(|v| v.as_bool());
    let battery = result
        .get("battery")
        .and_then(|v| v.as_u64())
        .map(|b| format!("{b}%"))
        .unwrap_or_else(|| "n/a".to_owned());
    let charging = result
        .get("charging")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tethering = result
        .get("tethering")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let hid = result
        .get("hid_connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut lines = vec![format!("State:         {state}")];
    if let Some(t) = transport {
        lines.push(format!("Transport:     {t}"));
    }
    if let Some(ip) = peer_ip {
        lines.push(format!("Peer IP:       {ip}"));
    }
    if state == "connected" {
        let enc_label = if encrypted.unwrap_or(false) {
            "E2E (AES-256-GCM)"
        } else {
            "Plaintext"
        };
        lines.push(format!("Encryption:    {enc_label}"));
    }
    lines.push(format!(
        "Battery:       {}{}",
        battery,
        if charging { " (charging)" } else { "" }
    ));
    lines.push(format!("Tethering:     {tethering}"));
    lines.push(format!("HID connected: {hid}"));
    lines
}

fn normalize_media_action(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "play-pause" | "play_pause" => Ok("play_pause"),
        "next" => Ok("next"),
        "prev" => Ok("prev"),
        "volume-up" | "volume_up" => Ok("volume_up"),
        "volume-down" | "volume_down" => Ok("volume_down"),
        "mute" => Ok("mute"),
        other => bail!("invalid phone media action '{other}'"),
    }
}

fn format_notifications_lines(val: &serde_json::Value) -> Vec<String> {
    let Some(items) = val.get("notifications").and_then(|v| v.as_array()) else {
        return vec!["No active notifications.".to_string()];
    };
    if items.is_empty() {
        return vec!["No active notifications.".to_string()];
    }

    let mut lines = Vec::with_capacity(items.len());
    for item in items {
        let key = item.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let app = item
            .get("app_name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| item.get("package").and_then(|v| v.as_str()))
            .unwrap_or("Android");
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let mut flags = Vec::new();
        if item.get("can_reply").and_then(|v| v.as_bool()).unwrap_or(false) {
            flags.push("reply");
        }
        if let Some(actions) = item.get("actions").and_then(|v| v.as_array())
            && !actions.is_empty()
        {
            let labels: Vec<&str> = actions
                .iter()
                .filter_map(|a| a.get("id").and_then(|v| v.as_str()))
                .collect();
            if !labels.is_empty() {
                lines.push(format!(
                    "[{app}] {title}: {text} (key={key}, actions=[{}]{})",
                    labels.join(","),
                    if flags.is_empty() { "" } else { ", reply" }
                ));
                continue;
            }
        }
        if flags.is_empty() {
            lines.push(format!("[{app}] {title}: {text} (key={key})"));
        } else {
            lines.push(format!("[{app}] {title}: {text} (key={key}, reply)"));
        }
    }
    lines
}

fn resolve_cli_send_path_with_cwd(raw: &str, cwd: &Path) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    let abs = if trimmed == "~" || trimmed.starts_with("~/") {
        expand_tilde(trimmed)
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    let resolved = fs::canonicalize(&abs).unwrap_or(abs);
    Ok(resolved.to_string_lossy().into_owned())
}

fn resolve_cli_send_path(raw: &str) -> Result<String> {
    let cwd = std::env::current_dir().context("failed to determine current working directory")?;
    resolve_cli_send_path_with_cwd(raw, &cwd)
}

fn print_ipc_result(res: Option<serde_json::Value>) -> Result<()> {
    if let Some(v) = res {
        println!("{}", serde_json::to_string(&v)?);
    } else {
        println!("ok");
    }
    Ok(())
}

async fn run_status(as_json: bool) -> Result<()> {
    let result = ipc_call("device.status", json!({}), Duration::from_secs(5))
        .await?
        .ok_or_else(|| anyhow!("empty result from device.status"))?;

    if as_json {
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }

    for line in format_status_lines(&result) {
        println!("{line}");
    }
    Ok(())
}

fn emit_line_stdout(line: &str) -> Result<bool> {
    let mut out = io::stdout().lock();
    if let Err(err) = writeln!(out, "{line}").and_then(|_| out.flush()) {
        if err.kind() == io::ErrorKind::BrokenPipe {
            return Ok(false);
        }
        return Err(err.into());
    }
    Ok(true)
}

async fn run_events(raw_mode: bool) -> Result<()> {
    let mut wb_state = if !raw_mode {
        match ipc_call("device.status", json!({}), Duration::from_secs(3)).await {
            Ok(Some(val)) => WaybarState::from_status(&val),
            _ => WaybarState::default(),
        }
    } else {
        WaybarState::default()
    };

    let sock_path = ipc::default_socket_path();
    let stream = UnixStream::connect(&sock_path).await.with_context(|| {
        format!(
            "failed to connect to controidd socket at {}",
            sock_path.display()
        )
    })?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let req = ClientIpcRequest {
        id: 1,
        method: "events.subscribe".to_owned(),
        params: json!({}),
    };
    let mut payload = serde_json::to_string(&req)?;
    payload.push('\n');
    write_half.write_all(payload.as_bytes()).await?;
    write_half.flush().await?;

    let ack_line = read_bounded_line(&mut reader, Duration::from_secs(5)).await?;
    let ack: ClientIpcResponse = serde_json::from_str(ack_line.trim_end())
        .context("invalid events.subscribe response JSON")?;
    if let Some(err) = ack.error {
        bail!("events.subscribe error ({}): {}", err.code, err.message);
    }

    if !raw_mode {
        let line = serde_json::to_string(&wb_state.to_waybar(None))?;
        if !emit_line_stdout(&line)? {
            return Ok(());
        }
    }

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        if line.len() > ipc::MAX_IPC_LINE_BYTES {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if raw_mode {
            if !emit_line_stdout(trimmed)? {
                break;
            }
        } else if let Ok(ev) = serde_json::from_str::<ClientIpcEvent>(trimmed) {
            wb_state.apply_event(&ev);
            let out_json = serde_json::to_string(&wb_state.to_waybar(Some(&ev)))?;
            if !emit_line_stdout(&out_json)? {
                break;
            }
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Pair { timeout } => run_pair(timeout).await,
        Commands::Connect => {
            let res = ipc_call("connection.resume", json!({}), Duration::from_secs(30)).await?;
            if let Some(v) = res {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                println!("ok");
            }
            Ok(())
        }
        Commands::Disconnect { hotspot_off } => {
            let method = if hotspot_off {
                "hotspot.disable"
            } else {
                "connection.disconnect"
            };
            let res = ipc_call(method, json!({}), Duration::from_secs(15)).await?;
            if let Some(v) = res {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                println!("ok");
            }
            Ok(())
        }
        Commands::Status { json } => run_status(json).await,
        Commands::Events { raw, .. } => run_events(raw).await,
        Commands::Hotspot { action } => {
            let method = match action.as_str() {
                "on" => "hotspot.enable",
                "off" => "hotspot.disable",
                other => bail!("invalid hotspot action '{other}' (expected 'on' or 'off')"),
            };
            let res = ipc_call(method, json!({}), Duration::from_secs(30)).await?;
            if let Some(v) = res {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                println!("ok");
            }
            Ok(())
        }
        Commands::Screen { command } => {
            let res = match command {
                ScreenCommands::Start {
                    max_fps,
                    bitrate_mbps,
                } => {
                    let cfg = load_config_or_default();
                    ipc_call(
                        "stream.start",
                        json!({
                            "max_fps": max_fps.unwrap_or(cfg.streaming.max_fps),
                            "bitrate_mbps": bitrate_mbps.unwrap_or(cfg.streaming.bitrate_mbps),
                        }),
                        Duration::from_secs(15),
                    )
                    .await?
                }
                ScreenCommands::Stop => ipc_call("stream.stop", json!({}), Duration::from_secs(10)).await?,
                ScreenCommands::Key { key } => {
                    ipc_call("input.key", json!({ "key": key }), Duration::from_secs(10)).await?
                }
            };
            if let Some(v) = res {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                println!("ok");
            }
            Ok(())
        }
        Commands::Files { command } => {
            let res = match command {
                FilesCommands::Mount { mount_point } => {
                    let params = match mount_point {
                        Some(mp) => json!({ "mount_point": mp }),
                        None => json!({}),
                    };
                    ipc_call("files.mount", params, Duration::from_secs(15)).await?
                }
                FilesCommands::Unmount => {
                    ipc_call("files.unmount", json!({}), Duration::from_secs(15)).await?
                }
                FilesCommands::Status => {
                    ipc_call("files.status", json!({}), Duration::from_secs(5)).await?
                }
            };
            if let Some(v) = res {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                println!("ok");
            }
            Ok(())
        }
        Commands::Clipboard { command } => match command {
            ClipboardCommands::Send { text, mime } => {
                let res = ipc_call(
                    "clipboard.send",
                    json!({ "mime": mime, "data": text }),
                    Duration::from_secs(10),
                )
                .await?;
                print_ipc_result(res)
            }
        },
        Commands::Open { url, title } => {
            let res = ipc_call(
                "handoff.open",
                json!({ "url": url, "title": title }),
                Duration::from_secs(10),
            )
            .await?;
            print_ipc_result(res)
        }
        Commands::FindPhone { stop, duration } => {
            let res = ipc_call(
                "device.find_phone",
                json!({ "active": !stop, "duration_secs": duration }),
                Duration::from_secs(10),
            )
            .await?;
            print_ipc_result(res)
        }
        Commands::Notify { command } => match command {
            NotifyCommands::List { json: as_json } => {
                let res = ipc_call("notifications.list", json!({}), Duration::from_secs(5))
                    .await?
                    .ok_or_else(|| anyhow!("empty result from notifications.list"))?;
                if as_json {
                    println!("{}", serde_json::to_string(&res)?);
                } else {
                    for line in format_notifications_lines(&res) {
                        println!("{line}");
                    }
                }
                Ok(())
            }
            NotifyCommands::Dismiss { key } => {
                let res = ipc_call(
                    "notifications.dismiss",
                    json!({ "key": key }),
                    Duration::from_secs(10),
                )
                .await?;
                print_ipc_result(res)
            }
            NotifyCommands::Reply { key, text } => {
                let res = ipc_call(
                    "notifications.reply",
                    json!({ "key": key, "text": text }),
                    Duration::from_secs(10),
                )
                .await?;
                print_ipc_result(res)
            }
            NotifyCommands::Action { key, action_id } => {
                let res = ipc_call(
                    "notifications.action",
                    json!({ "key": key, "action_id": action_id }),
                    Duration::from_secs(10),
                )
                .await?;
                print_ipc_result(res)
            }
        },
        Commands::Media { action } => {
            let normalized = normalize_media_action(&action)?;
            let res = ipc_call(
                "phone.media_control",
                json!({ "action": normalized }),
                Duration::from_secs(10),
            )
            .await?;
            print_ipc_result(res)
        }
        Commands::Send { files } => {
            for raw_file in files {
                let path = resolve_cli_send_path(&raw_file)?;
                let res = ipc_call(
                    "file.send",
                    json!({ "path": path }),
                    Duration::from_secs(15),
                )
                .await?;
                print_ipc_result(res)?;
            }
            Ok(())
        }
        Commands::Type { text } => {
            if text.is_empty() {
                bail!("text cannot be empty");
            }
            let res = ipc_call(
                "remote.type",
                json!({ "text": text }),
                Duration::from_secs(10),
            )
            .await?;
            print_ipc_result(res)
        }
        Commands::Control { toggle } => spawn_control_hud(toggle),
    }
}

fn control_hud_args(toggle: bool) -> Vec<&'static str> {
    if toggle {
        vec!["--control", "--toggle"]
    } else {
        vec!["--control"]
    }
}

fn spawn_control_hud(toggle: bool) -> Result<()> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("controid-gui"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        candidates.push(Path::new(&home).join(".local/bin/controid-gui"));
    }
    candidates.push(std::path::PathBuf::from("controid-gui"));

    let args = control_hud_args(toggle);
    let mut last_err = None;
    for bin in candidates {
        match std::process::Command::new(&bin)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_child) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }

    Err(anyhow!(
        "failed to launch controid-gui {}: {}",
        args.join(" "),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".to_owned())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waybar_state_formats_events_and_errors() {
        let mut st = WaybarState::from_status(&json!({
            "state": "connected",
            "battery": 85,
            "charging": false,
            "tethering": true,
            "hid_connected": true
        }));
        let out = st.to_waybar(None);
        assert_eq!(out.text, "Android 85%");
        assert_eq!(out.class, "connected");
        assert_eq!(out.percentage, Some(85));

        st.apply_event(&ClientIpcEvent {
            event: "stream.state".to_owned(),
            data: json!({"active": true, "width": 1080, "height": 2400}),
        });
        assert!(st.to_waybar(None).text.contains("[Stream]"));

        st.apply_event(&ClientIpcEvent {
            event: "link.state_changed".to_owned(),
            data: json!({"state": "idle", "ssid": "AndroidAP"}),
        });
        st.apply_event(&ClientIpcEvent {
            event: "error.tethering".to_owned(),
            data: json!({"code": "0x82", "message": "Carrier Provisioning Failed"}),
        });
        let err_out = st.to_waybar(None);
        assert_eq!(err_out.class, "error");
        assert!(err_out.tooltip.contains("0x82"));
    }

    #[test]
    fn parse_discovered_devices_supports_objects_and_tuples() {
        let obj_payload = json!({
            "devices": [
                {"mac": "AA:BB:CC:DD:EE:FF", "alias": "Pixel 8", "paired": true},
                {"address": "11:22:33:44:55:66", "name": ""}
            ]
        });
        let parsed = parse_discovered_devices(&obj_payload);
        assert_eq!(
            parsed,
            vec![
                ("AA:BB:CC:DD:EE:FF".to_owned(), Some("Pixel 8".to_owned()), true),
                ("11:22:33:44:55:66".to_owned(), None, false)
            ]
        );
    }

    #[test]
    fn parse_discovered_lan_devices_dedups_and_extracts_fields() {
        let payload = json!({
            "devices": [
                {"ip": "192.168.1.45", "port": 55777, "name": "Pixel 9", "paired": true},
                {"host": "192.168.1.45", "device_name": "Duplicate"},
                {"host": "192.168.1.90", "device_name": "Moto", "port": 0}
            ]
        });
        let parsed = parse_discovered_lan_devices(&payload);
        assert_eq!(
            parsed,
            vec![
                DiscoveredLanEntry {
                    ip: "192.168.1.45".to_string(),
                    port: 55777,
                    name: Some("Pixel 9".to_string()),
                    paired: true,
                },
                DiscoveredLanEntry {
                    ip: "192.168.1.90".to_string(),
                    port: 55777,
                    name: Some("Moto".to_string()),
                    paired: false,
                },
            ]
        );
    }

    #[test]
    fn status_formatting_displays_encryption_when_connected() {
        let enc_lines = format_status_lines(&json!({
            "state": "connected",
            "transport": "lan",
            "peer_ip": "192.168.1.45",
            "encrypted": true,
            "battery": 85,
            "charging": false,
            "tethering": false,
            "hid_connected": true,
        }));
        assert!(enc_lines.iter().any(|l| l == "Encryption:    E2E (AES-256-GCM)"));

        let plain_lines = format_status_lines(&json!({
            "state": "connected",
            "transport": "lan",
            "peer_ip": "192.168.1.45",
            "encrypted": false,
            "battery": 85,
            "charging": false,
            "tethering": false,
            "hid_connected": false,
        }));
        assert!(plain_lines.iter().any(|l| l == "Encryption:    Plaintext"));

        let idle_lines = format_status_lines(&json!({
            "state": "idle",
            "transport": "none",
            "peer_ip": null,
            "encrypted": false,
        }));
        assert!(!idle_lines.iter().any(|l| l.starts_with("Encryption:")));
    }

    #[test]
    fn continuity_cli_parsing_and_formatting() {
        assert_eq!(normalize_media_action("play-pause").unwrap(), "play_pause");
        assert_eq!(normalize_media_action("play_pause").unwrap(), "play_pause");
        assert_eq!(normalize_media_action("volume-up").unwrap(), "volume_up");
        assert_eq!(normalize_media_action("volume-down").unwrap(), "volume_down");
        assert_eq!(normalize_media_action("next").unwrap(), "next");
        assert_eq!(normalize_media_action("prev").unwrap(), "prev");
        assert_eq!(normalize_media_action("mute").unwrap(), "mute");
        assert!(normalize_media_action("stop").is_err());

        assert!(Cli::try_parse_from(["controid", "open", "https://example.com", "--title", "Docs"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "find-phone", "--stop", "--duration", "20"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "notify", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "notify", "dismiss", "k1"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "notify", "reply", "k1", "hi"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "notify", "action", "k1", "0"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "media", "play-pause"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "media", "play_pause"]).is_ok());
        assert!(Cli::try_parse_from(["controid", "media", "invalid"]).is_err());

        let empty_lines = format_notifications_lines(&json!({ "notifications": [] }));
        assert_eq!(empty_lines, vec!["No active notifications."]);

        let lines = format_notifications_lines(&json!({
            "notifications": [{
                "key": "0|com.whatsapp|1|null|100",
                "package": "com.whatsapp",
                "app_name": "WhatsApp",
                "title": "Ana",
                "text": "Hola",
                "can_reply": true,
                "actions": [{"id": "0", "label": "Marcar"}]
            }]
        }));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("[WhatsApp] Ana: Hola"));
        assert!(lines[0].contains("actions=[0]"));
        assert!(lines[0].contains("reply"));
    }

    #[test]
    fn send_and_type_cli_parsing_and_path_resolution() {
        let parsed_send =
            Cli::try_parse_from(["controid", "send", "photo.jpg", "./docs/a.pdf"]).unwrap();
        match parsed_send.command {
            Commands::Send { files } => assert_eq!(files, vec!["photo.jpg", "./docs/a.pdf"]),
            _ => panic!("expected Commands::Send"),
        }
        assert!(Cli::try_parse_from(["controid", "send"]).is_err());

        let parsed_type = Cli::try_parse_from(["controid", "type", "Hola Android!"]).unwrap();
        match parsed_type.command {
            Commands::Type { text } => assert_eq!(text, "Hola Android!"),
            _ => panic!("expected Commands::Type"),
        }
        assert!(Cli::try_parse_from(["controid", "type"]).is_err());

        assert!(resolve_cli_send_path("   ").is_err());

        let base = std::env::temp_dir().join(format!(
            "controid-cli-path-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file = base.join("target.txt");
        std::fs::write(&file, b"ok").unwrap();

        let resolved = resolve_cli_send_path_with_cwd("../target.txt", &sub).unwrap();
        assert_eq!(
            Path::new(&resolved),
            std::fs::canonicalize(&file).unwrap().as_path()
        );

        let missing_rel = resolve_cli_send_path_with_cwd("missing.bin", &sub).unwrap();
        assert_eq!(Path::new(&missing_rel), sub.join("missing.bin").as_path());

        let tilde_path = resolve_cli_send_path_with_cwd("~/Downloads/test.bin", &sub).unwrap();
        assert!(!tilde_path.starts_with(&*sub.to_string_lossy()));
        assert!(tilde_path.ends_with("Downloads/test.bin"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn control_cli_parsing_and_hud_args() {
        let parsed = Cli::try_parse_from(["controid", "control"]).unwrap();
        match parsed.command {
            Commands::Control { toggle } => assert!(!toggle),
            _ => panic!("expected Commands::Control"),
        }

        let parsed_toggle = Cli::try_parse_from(["controid", "control", "--toggle"]).unwrap();
        match parsed_toggle.command {
            Commands::Control { toggle } => assert!(toggle),
            _ => panic!("expected Commands::Control"),
        }

        assert_eq!(control_hud_args(false), vec!["--control"]);
        assert_eq!(control_hud_args(true), vec!["--control", "--toggle"]);
    }
}

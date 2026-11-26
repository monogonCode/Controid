use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, MessageStream};

pub struct NetworkManagerClient;

const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const NM_SETTINGS_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const NM_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const NM_WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_AP_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const NM_ACTIVE_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const NM_IP4_CONFIG_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const NM_DBUS_TIMEOUT: Duration = Duration::from_secs(6);

const NM_DEVICE_TYPE_WIFI: u32 = 2;

const NM_STATE_CONNECTED_SITE: u32 = 60;

const NM_DEVICE_STATE_UNKNOWN: u32 = 0;
const NM_DEVICE_STATE_UNMANAGED: u32 = 10;
const NM_DEVICE_STATE_UNAVAILABLE: u32 = 20;
const NM_DEVICE_STATE_ACTIVATED: u32 = 100;
const NM_DEVICE_STATE_DEACTIVATING: u32 = 110;

const NM_ACTIVE_CONN_STATE_ACTIVATED: u32 = 2;
const NM_ACTIVE_CONN_STATE_DEACTIVATING: u32 = 3;
const NM_ACTIVE_CONN_STATE_DEACTIVATED: u32 = 4;

async fn get_prop<T>(conn: &zbus::Connection, path: &str, iface: &str, prop: &str) -> Result<T>
where
    T: TryFrom<OwnedValue>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    let reply = tokio::time::timeout(
        NM_DBUS_TIMEOUT,
        conn.call_method(
            Some(NM_SERVICE),
            path,
            Some(DBUS_PROPS_IFACE),
            "Get",
            &(iface, prop),
        ),
    )
    .await
    .with_context(|| format!("D-Bus timeout reading {iface}.{prop} on {path}"))?
    .with_context(|| format!("D-Bus Get {iface}.{prop} on {path}"))?;
    let val: OwnedValue = reply.body().deserialize()?;
    T::try_from(val).map_err(|e| anyhow!("invalid type for {iface}.{prop} on {path}: {e}"))
}

async fn get_devices(conn: &zbus::Connection) -> Result<Vec<OwnedObjectPath>> {
    let reply = tokio::time::timeout(
        NM_DBUS_TIMEOUT,
        conn.call_method(Some(NM_SERVICE), NM_PATH, Some(NM_IFACE), "GetDevices", &()),
    )
    .await
    .context("NetworkManager GetDevices timed out")?
    .context("NetworkManager GetDevices failed")?;
    Ok(reply.body().deserialize()?)
}

async fn connection_matches_ssid(
    conn: &zbus::Connection,
    conn_path: &str,
    ssid_bytes: &[u8],
) -> bool {
    let reply = match conn
        .call_method(
            Some(NM_SERVICE),
            conn_path,
            Some(NM_SETTINGS_CONN_IFACE),
            "GetSettings",
            &(),
        )
        .await
    {
        Ok(r) => r,
        Err(_) => return false,
    };
    let Ok(settings) = reply
        .body()
        .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
    else {
        return false;
    };
    let Some(wifi) = settings.get("802-11-wireless") else {
        return false;
    };
    let Some(ssid_val) = wifi.get("ssid") else {
        return false;
    };
    let Ok(arr) = <&zbus::zvariant::Array>::try_from(ssid_val) else {
        return false;
    };
    let Ok(bytes) = arr
        .iter()
        .map(u8::try_from)
        .collect::<std::result::Result<Vec<u8>, _>>()
    else {
        return false;
    };
    bytes == ssid_bytes
}

async fn wifi_device_active_on_ssid(
    conn: &zbus::Connection,
    dev_path: &str,
    ssid_bytes: &[u8],
) -> bool {
    let Ok(state) = get_prop::<u32>(conn, dev_path, NM_DEVICE_IFACE, "State").await else {
        return false;
    };
    if state != NM_DEVICE_STATE_ACTIVATED {
        return false;
    }

    if let Ok(ap_path) =
        get_prop::<OwnedObjectPath>(conn, dev_path, NM_WIRELESS_IFACE, "ActiveAccessPoint").await
        && ap_path.as_str() != "/"
        && let Ok(ap_ssid) = get_prop::<Vec<u8>>(conn, ap_path.as_str(), NM_AP_IFACE, "Ssid").await
        && ap_ssid == ssid_bytes
    {
        return true;
    }

    if let Ok(active_conn_path) =
        get_prop::<OwnedObjectPath>(conn, dev_path, NM_DEVICE_IFACE, "ActiveConnection").await
        && active_conn_path.as_str() != "/"
        && let Ok(conn_path) = get_prop::<OwnedObjectPath>(
            conn,
            active_conn_path.as_str(),
            NM_ACTIVE_CONN_IFACE,
            "Connection",
        )
        .await
    {
        return connection_matches_ssid(conn, conn_path.as_str(), ssid_bytes).await;
    }

    false
}

pub async fn is_nm_available(conn: &zbus::Connection) -> bool {
    tokio::time::timeout(
        Duration::from_secs(2),
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(NM_SERVICE,),
        ),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .and_then(|reply| reply.body().deserialize::<bool>().ok())
    .unwrap_or(false)
}

pub async fn is_ssid_active(conn: &zbus::Connection, ssid: &str) -> Result<bool> {
    if ssid.is_empty() {
        return Ok(false);
    }
    if is_nm_available(conn).await {
        let ssid_bytes = ssid.as_bytes();
        for dev in get_devices(conn).await? {
            let Ok(dev_type) = get_prop::<u32>(conn, dev.as_str(), NM_DEVICE_IFACE, "DeviceType").await
            else {
                continue;
            };
            if dev_type == NM_DEVICE_TYPE_WIFI
                && wifi_device_active_on_ssid(conn, dev.as_str(), ssid_bytes).await
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    Ok(fallback_is_ssid_active(ssid).await)
}

pub async fn get_active_wifi_gateway(conn: &zbus::Connection, ssid: &str) -> Result<Option<String>> {
    if is_nm_available(conn).await {
        let ssid_bytes = ssid.trim().as_bytes();
        if let Ok(devices) = get_devices(conn).await {
            for dev in devices {
                let Ok(dev_type) =
                    get_prop::<u32>(conn, dev.as_str(), NM_DEVICE_IFACE, "DeviceType").await
                else {
                    continue;
                };
                if dev_type != NM_DEVICE_TYPE_WIFI {
                    continue;
                }
                let Ok(state) = get_prop::<u32>(conn, dev.as_str(), NM_DEVICE_IFACE, "State").await
                else {
                    continue;
                };
                if state != NM_DEVICE_STATE_ACTIVATED {
                    continue;
                }
                if !ssid_bytes.is_empty()
                    && !wifi_device_active_on_ssid(conn, dev.as_str(), ssid_bytes).await
                {
                    continue;
                }
                let Ok(ip4_path) =
                    get_prop::<OwnedObjectPath>(conn, dev.as_str(), NM_DEVICE_IFACE, "Ip4Config")
                        .await
                else {
                    continue;
                };
                if ip4_path.as_str() == "/" {
                    continue;
                }
                if let Ok(gw) =
                    get_prop::<String>(conn, ip4_path.as_str(), NM_IP4_CONFIG_IFACE, "Gateway")
                        .await
                {
                    let trimmed = gw.trim();
                    if !trimmed.is_empty() && trimmed != "0.0.0.0" {
                        return Ok(Some(trimmed.to_string()));
                    }
                }
                if let Ok(routes) = get_prop::<Vec<HashMap<String, OwnedValue>>>(
                    conn,
                    ip4_path.as_str(),
                    NM_IP4_CONFIG_IFACE,
                    "RouteData",
                )
                .await
                {
                    for route in routes {
                        if let Some(nh) = route
                            .get("next-hop")
                            .and_then(|v| <&str>::try_from(v).ok())
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "0.0.0.0")
                        {
                            return Ok(Some(nh.to_string()));
                        }
                    }
                }
            }
        }
    }

    let allow_wired_fallback = ssid.trim().is_empty();
    Ok(read_proc_net_route_gateway(allow_wired_fallback))
}

pub async fn wait_for_wifi_ipv4_gateway(
    conn: &zbus::Connection,
    ssid: &str,
    timeout: Duration,
) -> Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(gw) = get_active_wifi_gateway(conn, ssid).await? {
            return Ok(Some(gw));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let step = (deadline - now).min(Duration::from_millis(250));
        tokio::time::sleep(step).await;
    }
}

pub async fn has_active_lan_uplink(conn: &zbus::Connection) -> bool {
    if is_nm_available(conn).await
        && let Ok(state) = get_prop::<u32>(conn, NM_PATH, NM_IFACE, "State").await
        && state >= NM_STATE_CONNECTED_SITE
    {
        return true;
    }
    read_proc_net_route_gateway(true).is_some()
}

async fn find_saved_connection(conn: &zbus::Connection, ssid: &str) -> Result<OwnedObjectPath> {
    let reply = conn
        .call_method(
            Some(NM_SERVICE),
            NM_SETTINGS_PATH,
            Some(NM_SETTINGS_IFACE),
            "ListConnections",
            &(),
        )
        .await
        .context("NetworkManager Settings.ListConnections failed")?;
    let conns: Vec<OwnedObjectPath> = reply.body().deserialize()?;
    let ssid_bytes = ssid.as_bytes();

    for cpath in conns {
        if connection_matches_ssid(conn, cpath.as_str(), ssid_bytes).await {
            return Ok(cpath);
        }
    }

    bail!("no NetworkManager saved Wi-Fi connection profile found for SSID '{ssid}'")
}

async fn wait_for_ready_wifi_device(
    conn: &zbus::Connection,
    ssid_bytes: &[u8],
    deadline: Instant,
) -> Result<Option<OwnedObjectPath>> {
    let state_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NM_SERVICE)?
        .interface(NM_DEVICE_IFACE)?
        .member("StateChanged")?
        .build();
    let mut state_stream = MessageStream::for_match_rule(state_rule, conn, Some(32))
        .await
        .ok();

    let mut saw_unavailable_wifi = false;
    loop {
        let devices = get_devices(conn).await?;
        let mut ready_dev: Option<OwnedObjectPath> = None;

        for dev in devices {
            let Ok(dev_type) =
                get_prop::<u32>(conn, dev.as_str(), NM_DEVICE_IFACE, "DeviceType").await
            else {
                continue;
            };
            if dev_type != NM_DEVICE_TYPE_WIFI {
                continue;
            }
            if wifi_device_active_on_ssid(conn, dev.as_str(), ssid_bytes).await {
                return Ok(None);
            }
            let state = get_prop::<u32>(conn, dev.as_str(), NM_DEVICE_IFACE, "State")
                .await
                .unwrap_or(NM_DEVICE_STATE_UNKNOWN);

            if matches!(
                state,
                NM_DEVICE_STATE_UNKNOWN
                    | NM_DEVICE_STATE_UNMANAGED
                    | NM_DEVICE_STATE_UNAVAILABLE
                    | NM_DEVICE_STATE_DEACTIVATING
            ) {
                saw_unavailable_wifi = true;
                debug!(device = %dev, state, "Wi-Fi interface not ready yet; waiting");
            } else if ready_dev.is_none() {
                ready_dev = Some(dev);
            }
        }

        if let Some(dev) = ready_dev {
            return Ok(Some(dev));
        }

        let now = Instant::now();
        if now >= deadline {
            if saw_unavailable_wifi {
                bail!("Wi-Fi interface remained unavailable/unmanaged after wake");
            }
            bail!("no Wi-Fi interface found in NetworkManager");
        }

        let wait_step = (deadline - now).min(Duration::from_millis(300));
        if let Some(stream) = state_stream.as_mut() {
            let _ = tokio::time::timeout(wait_step, stream.next()).await;
        } else {
            tokio::time::sleep(wait_step).await;
        }
    }
}

async fn find_ap_for_ssid(
    conn: &zbus::Connection,
    wifi_dev_path: &str,
    ssid_bytes: &[u8],
) -> Result<Option<OwnedObjectPath>> {
    let reply = conn
        .call_method(
            Some(NM_SERVICE),
            wifi_dev_path,
            Some(NM_WIRELESS_IFACE),
            "GetAccessPoints",
            &(),
        )
        .await
        .with_context(|| format!("GetAccessPoints failed on {wifi_dev_path}"))?;
    let aps: Vec<OwnedObjectPath> = reply.body().deserialize()?;

    for ap in aps {
        if let Ok(ap_ssid) = get_prop::<Vec<u8>>(conn, ap.as_str(), NM_AP_IFACE, "Ssid").await
            && ap_ssid == ssid_bytes
        {
            return Ok(Some(ap));
        }
    }
    Ok(None)
}

async fn scan_and_find_ap(
    conn: &zbus::Connection,
    wifi_dev_path: &str,
    ssid: &str,
    deadline: Instant,
) -> Result<OwnedObjectPath> {
    let ssid_bytes = ssid.as_bytes();

    let ap_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NM_SERVICE)?
        .path(wifi_dev_path)?
        .interface(NM_WIRELESS_IFACE)?
        .member("AccessPointAdded")?
        .build();
    let mut ap_stream = MessageStream::for_match_rule(ap_rule, conn, Some(64))
        .await
        .ok();

    if let Some(ap) = find_ap_for_ssid(conn, wifi_dev_path, ssid_bytes).await? {
        return Ok(ap);
    }

    async fn request_wifi_scan(c: &zbus::Connection, wifi_dev_path: &str) {
        let empty: HashMap<&str, Value<'_>> = HashMap::new();
        if let Err(err) = c
            .call_method(
                Some(NM_SERVICE),
                wifi_dev_path,
                Some(NM_WIRELESS_IFACE),
                "RequestScan",
                &(empty,),
            )
            .await
        {
            debug!(error = %err, "NetworkManager RequestScan returned non-fatal error");
        }
    }

    request_wifi_scan(conn, wifi_dev_path).await;
    let mut last_scan = Instant::now();

    loop {
        if let Some(ap) = find_ap_for_ssid(conn, wifi_dev_path, ssid_bytes).await? {
            return Ok(ap);
        }

        let now = Instant::now();
        if now >= deadline {
            bail!("hotspot SSID '{ssid}' not found in Wi-Fi scan");
        }

        if now.duration_since(last_scan) >= Duration::from_secs(4) {
            request_wifi_scan(conn, wifi_dev_path).await;
            last_scan = Instant::now();
        }

        let wait_step = (deadline - Instant::now()).min(Duration::from_millis(500));
        if let Some(stream) = ap_stream.as_mut() {
            if let Ok(Some(Ok(msg))) = tokio::time::timeout(wait_step, stream.next()).await
                && let Ok(ap) = msg.body().deserialize::<OwnedObjectPath>()
                && let Ok(ap_ssid) =
                    get_prop::<Vec<u8>>(conn, ap.as_str(), NM_AP_IFACE, "Ssid").await
                && ap_ssid == ssid_bytes
            {
                return Ok(ap);
            }
        } else {
            tokio::time::sleep(wait_step).await;
        }
    }
}

pub async fn connect_hotspot_ssid(
    conn: &zbus::Connection,
    ssid: &str,
    timeout_secs: u64,
) -> Result<()> {
    if ssid.trim().is_empty() {
        bail!("hotspot SSID is empty; configure device.hotspot_ssid first");
    }

    if is_nm_available(conn).await {
        return connect_hotspot_ssid_nm(conn, ssid, timeout_secs).await;
    }

    warn!(
        ssid,
        "NetworkManager D-Bus service unavailable; trying iwd/manual Wi-Fi fallback"
    );
    if fallback_is_ssid_active(ssid).await {
        info!(ssid, "already connected to target hotspot SSID via non-NM stack");
        return Ok(());
    }

    if let Some(dev) = find_iwd_station_device().await {
        return connect_hotspot_ssid_iwd(&dev, ssid, timeout_secs).await;
    }

    bail!(
        "NetworkManager is not running and iwd (iwctl) was not found; connect Wi-Fi manually to '{ssid}' or set connection_mode = 'lan' with direct_host"
    );
}

async fn connect_hotspot_ssid_nm(
    conn: &zbus::Connection,
    ssid: &str,
    timeout_secs: u64,
) -> Result<()> {

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let ssid_bytes = ssid.as_bytes();

    let Some(wifi_dev_path) = wait_for_ready_wifi_device(conn, ssid_bytes, deadline).await? else {
        info!(ssid, "already connected to target hotspot SSID");
        return Ok(());
    };

    let saved_conn_path = find_saved_connection(conn, ssid).await?;
    let ap_path = scan_and_find_ap(conn, wifi_dev_path.as_str(), ssid, deadline).await?;

    let active_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(NM_SERVICE)?
        .interface(NM_ACTIVE_CONN_IFACE)?
        .member("StateChanged")?
        .build();
    let mut active_stream = MessageStream::for_match_rule(active_rule, conn, Some(32))
        .await
        .ok();

    let reply = conn
        .call_method(
            Some(NM_SERVICE),
            NM_PATH,
            Some(NM_IFACE),
            "ActivateConnection",
            &(
                &*saved_conn_path,
                &*wifi_dev_path,
                &*ap_path,
            ),
        )
        .await
        .context("NetworkManager ActivateConnection failed")?;
    let active_conn_path: OwnedObjectPath = reply.body().deserialize()?;
    info!(ssid, active_connection = %active_conn_path, "activating hotspot Wi-Fi connection");

    loop {
        match get_prop::<u32>(conn, active_conn_path.as_str(), NM_ACTIVE_CONN_IFACE, "State").await
        {
            Ok(NM_ACTIVE_CONN_STATE_ACTIVATED) => {
                info!(ssid, "NetworkManager Wi-Fi hotspot connection activated");
                return Ok(());
            }
            Ok(s @ (NM_ACTIVE_CONN_STATE_DEACTIVATING | NM_ACTIVE_CONN_STATE_DEACTIVATED)) => {
                bail!("NetworkManager connection to '{ssid}' deactivated (state={s})");
            }
            Ok(_) => {}
            Err(_) => {
                if is_ssid_active(conn, ssid).await.unwrap_or(false) {
                    return Ok(());
                }
            }
        }

        let now = Instant::now();
        if now >= deadline {
            bail!("timed out waiting for NetworkManager Wi-Fi activation of '{ssid}'");
        }

        let wait_step = (deadline - now).min(Duration::from_millis(500));
        if let Some(stream) = active_stream.as_mut() {
            if let Ok(Some(Ok(msg))) = tokio::time::timeout(wait_step, stream.next()).await
                && msg
                    .header()
                    .path()
                    .is_some_and(|p| p.as_str() == active_conn_path.as_str())
                && let Ok((state, reason)) = msg.body().deserialize::<(u32, u32)>()
            {
                if state == NM_ACTIVE_CONN_STATE_ACTIVATED {
                    info!(ssid, "NetworkManager Wi-Fi hotspot connection activated");
                    return Ok(());
                }
                if state == NM_ACTIVE_CONN_STATE_DEACTIVATING
                    || state == NM_ACTIVE_CONN_STATE_DEACTIVATED
                {
                    bail!(
                        "NetworkManager connection to '{ssid}' failed (state={state}, reason={reason})"
                    );
                }
            }
        } else {
            tokio::time::sleep(wait_step).await;
        }
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

async fn run_quiet_cmd(program: &str, args: &[&str], timeout_dur: Duration) -> Option<String> {
    let fut = Command::new(program).args(args).output();
    let out = tokio::time::timeout(timeout_dur, fut).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(strip_ansi(&String::from_utf8_lossy(&out.stdout)))
}

fn list_wireless_ifaces() -> Vec<String> {
    let mut ifaces = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/net") else {
        return ifaces;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().join("wireless").exists() || entry.path().join("phy80211").exists() {
            ifaces.push(name);
        }
    }
    ifaces.sort();
    ifaces
}

fn parse_iwd_connected_ssid(station_show: &str) -> Option<String> {
    let mut connected = false;
    let mut network: Option<String> = None;
    for raw in station_show.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("State") {
            let state = rest.trim();
            connected = state.eq_ignore_ascii_case("connected");
        } else if let Some(rest) = line.strip_prefix("Connected network") {
            let name = rest.trim();
            if !name.is_empty() {
                network = Some(name.to_owned());
            }
        }
    }
    if connected { network } else { None }
}

fn parse_iwd_station_device(device_list: &str) -> Option<String> {
    for raw in device_list.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("Devices")
            || line.starts_with('-')
            || line.starts_with("Name")
        {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3
            && cols.contains(&"station")
            && cols.contains(&"on")
        {
            return Some(cols[0].to_owned());
        }
    }
    None
}

async fn find_iwd_station_device() -> Option<String> {
    if let Some(out) = run_quiet_cmd("iwctl", &["device", "list"], Duration::from_secs(2)).await
        && let Some(dev) = parse_iwd_station_device(&out)
    {
        return Some(dev);
    }
    for iface in list_wireless_ifaces() {
        if run_quiet_cmd("iwctl", &["station", &iface, "show"], Duration::from_secs(2))
            .await
            .is_some()
        {
            return Some(iface);
        }
    }
    None
}

async fn fallback_is_ssid_active(ssid: &str) -> bool {
    if let Some(out) = run_quiet_cmd("iwgetid", &["-r"], Duration::from_secs(2)).await
        && out.lines().any(|line| line.trim() == ssid)
    {
        return true;
    }

    for iface in list_wireless_ifaces() {
        if let Some(out) =
            run_quiet_cmd("iwctl", &["station", &iface, "show"], Duration::from_secs(2)).await
            && parse_iwd_connected_ssid(&out).as_deref() == Some(ssid)
        {
            return true;
        }
        if let Some(out) =
            run_quiet_cmd("iw", &["dev", &iface, "link"], Duration::from_secs(2)).await
            && out.lines().any(|line| {
                line.trim()
                    .strip_prefix("SSID:")
                    .is_some_and(|s| s.trim() == ssid)
            })
        {
            return true;
        }
    }

    false
}

async fn connect_hotspot_ssid_iwd(dev: &str, ssid: &str, timeout_secs: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let _ = run_quiet_cmd("iwctl", &["station", dev, "scan"], Duration::from_secs(4)).await;
    tokio::time::sleep(Duration::from_millis(800)).await;

    info!(device = dev, ssid, "connecting to hotspot Wi-Fi via iwd (iwctl)");
    let connect_out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("iwctl")
            .args(["station", dev, "connect", ssid])
            .output(),
    )
    .await
    .context("iwctl station connect timed out")?
    .context("failed to execute iwctl")?;

    if !connect_out.status.success() {
        let stderr = strip_ansi(&String::from_utf8_lossy(&connect_out.stderr));
        let stdout = strip_ansi(&String::from_utf8_lossy(&connect_out.stdout));
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_owned()
        } else {
            stdout.trim().to_owned()
        };
        bail!("iwctl connect to '{ssid}' failed: {msg}");
    }

    loop {
        if let Some(show) =
            run_quiet_cmd("iwctl", &["station", dev, "show"], Duration::from_secs(2)).await
            && parse_iwd_connected_ssid(&show).as_deref() == Some(ssid)
        {
            info!(device = dev, ssid, "iwd Wi-Fi hotspot connection activated");
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for iwd Wi-Fi activation of '{ssid}'");
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

fn parse_proc_net_route_gateway(
    content: &str,
    is_wireless: impl Fn(&str) -> bool,
    allow_wired_fallback: bool,
) -> Option<String> {
    let mut fallback_gw: Option<String> = None;

    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        if iface == "lo" {
            continue;
        }
        let dest = cols[1];
        let gw_hex = cols[2];
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        // RTF_UP (0x1) | RTF_GATEWAY (0x2)
        if dest != "00000000" || (flags & 0x3) != 0x3 {
            continue;
        }
        let Ok(raw_ne) = u32::from_str_radix(gw_hex, 16) else {
            continue;
        };
        if raw_ne == 0 {
            continue;
        }
        let ip = Ipv4Addr::from(raw_ne.to_ne_bytes());
        if is_wireless(iface) {
            return Some(ip.to_string());
        }
        if allow_wired_fallback && fallback_gw.is_none() {
            fallback_gw = Some(ip.to_string());
        }
    }

    if allow_wired_fallback {
        fallback_gw
    } else {
        None
    }
}

fn read_proc_net_route_gateway(allow_wired_fallback: bool) -> Option<String> {
    let content = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route_gateway(
        &content,
        |iface| {
            Path::new("/sys/class/net").join(iface).join("wireless").exists()
                || Path::new("/sys/class/net").join(iface).join("phy80211").exists()
        },
        allow_wired_fallback,
    )
}

pub fn is_rfc1918_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

pub fn is_vpn_interface_name(iface: &str) -> bool {
    let lower = iface.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    [
        "tailscale",
        "wg",
        "tun",
        "tap",
        "mullvad",
        "proton",
        "nordlynx",
        "zt",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

pub fn parse_ip_route_get_dev(output: &str) -> Option<String> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    let mut tokens = line.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "dev" {
            let iface = tokens.next()?.trim();
            if !iface.is_empty() && iface != "\\" {
                return Some(iface.to_owned());
            }
            return None;
        }
    }
    None
}

pub async fn detect_vpn_route_intercept(target_ip: &str) -> Option<String> {
    let trimmed = target_ip.trim();
    let Ok(ip) = trimmed.parse::<Ipv4Addr>() else {
        return None;
    };
    if !is_rfc1918_ipv4(ip) {
        return None;
    }
    let out = run_quiet_cmd("ip", &["-o", "route", "get", trimmed], Duration::from_secs(2)).await?;
    let dev = parse_ip_route_get_dev(&out)?;
    if is_vpn_interface_name(&dev) {
        Some(dev)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iwd_outputs_and_strips_ansi() {
        let dev_list = "\x1b[0mDevices in Station Mode\n-------------------------\n  Name       Address           Powered   Adapter   Mode\n  wlan0      aa:bb:cc:dd:ee:ff on        phy0      station\n";
        assert_eq!(parse_iwd_station_device(dev_list).as_deref(), Some("wlan0"));

        let station_show = "                                 Station: wlan0\n--------------------------------------------------------------------------------\n  Settable  Property              Value\n            Scanning              no\n            State                 connected\n            Connected network     MyPhoneAP\n";
        assert_eq!(
            parse_iwd_connected_ssid(station_show).as_deref(),
            Some("MyPhoneAP")
        );
    }

    #[test]
    fn parses_proc_net_route_default_gateway_preferring_wireless() {
        let route_table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlan0\t00000000\t012BA8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
";
        // 0x012BA8C0 in little-endian u32 -> bytes [C0, A8, 2B, 01] = 192.168.43.1
        let gw = parse_proc_net_route_gateway(route_table, |iface| iface == "wlan0", true);
        assert_eq!(gw.as_deref(), Some("192.168.43.1"));

        let wired_only = parse_proc_net_route_gateway(route_table, |_| false, true);
        assert_eq!(wired_only.as_deref(), Some("192.168.1.1"));

        let wired_disallowed = parse_proc_net_route_gateway(route_table, |_| false, false);
        assert_eq!(wired_disallowed, None);
    }

    #[test]
    fn parse_proc_net_route_ignores_wired_eth0_when_wlan0_has_no_default_route() {
        let route_table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlan0\t002BA8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            parse_proc_net_route_gateway(route_table, |iface| iface == "wlan0", false),
            None
        );
        assert_eq!(
            parse_proc_net_route_gateway(route_table, |iface| iface == "wlan0", true).as_deref(),
            Some("192.168.1.1")
        );
    }

    #[test]
    fn rfc1918_ipv4_classification() {
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(10, 255, 255, 254)));
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(172, 16, 0, 1)));
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(172, 31, 255, 254)));
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(192, 168, 0, 1)));
        assert!(is_rfc1918_ipv4(Ipv4Addr::new(192, 168, 255, 254)));

        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(172, 15, 255, 255)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(172, 32, 0, 1)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(192, 167, 1, 1)));
        assert!(!is_rfc1918_ipv4(Ipv4Addr::new(11, 0, 0, 1)));
    }

    #[test]
    fn vpn_interface_name_detection() {
        for vpn in [
            "tailscale0",
            "TAILSCALE1",
            "wg0",
            "wg-mullvad",
            "tun0",
            "tap0",
            "mullvad-us",
            "proton0",
            "nordlynx",
            "zt0",
            "ZTC3X",
        ] {
            assert!(is_vpn_interface_name(vpn), "expected VPN iface for {vpn}");
        }

        for non_vpn in ["wlan0", "wlp2s0", "eth0", "enp0s31f6", "lo", "docker0", "", "  "] {
            assert!(
                !is_vpn_interface_name(non_vpn),
                "expected non-VPN iface for {non_vpn}"
            );
        }
    }

    #[test]
    fn ip_route_get_dev_parsing_for_vpn_and_lan() {
        let ts_out = "192.168.1.45 via 100.100.100.100 dev tailscale0 table 52 src 100.64.0.2 uid 1000 \\    cache ";
        let ts_dev = parse_ip_route_get_dev(ts_out).unwrap();
        assert_eq!(ts_dev, "tailscale0");
        assert!(is_vpn_interface_name(&ts_dev));

        let wlan_out = "192.168.1.45 dev wlan0 src 192.168.1.10 uid 1000 \\    cache ";
        let wlan_dev = parse_ip_route_get_dev(wlan_out).unwrap();
        assert_eq!(wlan_dev, "wlan0");
        assert!(!is_vpn_interface_name(&wlan_dev));

        let wg_out = "10.0.0.5 dev wg0 table 51820 src 10.66.66.2 uid 1000";
        let wg_dev = parse_ip_route_get_dev(wg_out).unwrap();
        assert_eq!(wg_dev, "wg0");
        assert!(is_vpn_interface_name(&wg_dev));

        assert_eq!(parse_ip_route_get_dev(""), None);
        assert_eq!(parse_ip_route_get_dev("RTNETLINK answers: Network is unreachable"), None);
        assert_eq!(parse_ip_route_get_dev("192.168.1.45 dev"), None);
        assert_eq!(parse_ip_route_get_dev("192.168.1.45 dev \\"), None);
    }
}

use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

pub const DEFAULT_DISCOVERY_PORT: u16 = 55778;
pub const DISCOVERY_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 77);
pub const DISCOVERY_MAGIC: &str = "CONTROID_DISC_V1";

const MAX_DISCOVERY_PACKET_BYTES: usize = 1024;
const PROBE_BURST_GAP: Duration = Duration::from_millis(250);
const PROBE_CHANNEL_CAPACITY: usize = 16;

/// Compute the 32-char lowercase hex SHA-256 fingerprint (first 16 bytes) of an Ed25519 public key.
pub fn pubkey_fingerprint_hex(pubkey: &[u8; 32]) -> String {
    let d = digest(&SHA256, pubkey);
    hex::encode(&d.as_ref()[..16])
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryPacket {
    pub magic: String,
    pub kind: String,
    pub role: String,
    #[serde(default)]
    pub tcp_port: u16,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub pubkey_fp: Option<String>,
    #[serde(default)]
    pub paired_fp: Option<String>,
    #[serde(default)]
    pub lan_ips: Vec<String>,
    #[serde(default)]
    pub hotspot_active: bool,
    #[serde(default)]
    pub hotspot_ssid: Option<String>,
    #[serde(default)]
    pub request_connect: bool,
    #[serde(default)]
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredLanPeer {
    pub ip: String,
    pub port: u16,
    pub device_name: Option<String>,
    pub paired_fp: Option<String>,
    pub hotspot_active: bool,
    pub hotspot_ssid: Option<String>,
    pub request_connect: bool,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone)]
struct CachedPeerEntry {
    peer: DiscoveredLanPeer,
    seen_at: Instant,
}

#[derive(Clone)]
pub struct LanDiscoveryHandle {
    cache: Arc<RwLock<HashMap<String, CachedPeerEntry>>>,
    probe_tx: mpsc::Sender<()>,
    local_addr: Option<SocketAddr>,
}

impl LanDiscoveryHandle {
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    pub async fn cached_peers(&self, max_age: Duration) -> Vec<DiscoveredLanPeer> {
        let now = Instant::now();
        let guard = self.cache.read().await;
        let mut peers: Vec<DiscoveredLanPeer> = guard
            .values()
            .filter(|entry| now.saturating_duration_since(entry.seen_at) <= max_age)
            .map(|entry| entry.peer.clone())
            .collect();
        sort_peers(&mut peers);
        peers
    }

    pub async fn probe_once(&self, timeout: Duration) -> Vec<DiscoveredLanPeer> {
        let start = Instant::now();
        if self.probe_tx.is_closed() {
            return Vec::new();
        }

        let _ = self.probe_tx.try_send(());
        let deadline = start + timeout;
        let second_probe_at = start + PROBE_BURST_GAP;

        if second_probe_at < deadline {
            tokio::select! {
                _ = tokio::time::sleep_until(second_probe_at) => {
                    let _ = self.probe_tx.try_send(());
                }
                _ = self.probe_tx.closed() => {
                    return self.peers_seen_since(start).await;
                }
            }
        }

        let now = Instant::now();
        if now < deadline {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = self.probe_tx.closed() => {}
            }
        }

        self.peers_seen_since(start).await
    }

    pub fn trigger_probe(&self) {
        let _ = self.probe_tx.try_send(());
    }

    async fn peers_seen_since(&self, start: Instant) -> Vec<DiscoveredLanPeer> {
        let guard = self.cache.read().await;
        let mut peers: Vec<DiscoveredLanPeer> = guard
            .values()
            .filter(|entry| entry.seen_at >= start)
            .map(|entry| entry.peer.clone())
            .collect();
        sort_peers(&mut peers);
        peers
    }
}

fn sort_peers(peers: &mut [DiscoveredLanPeer]) {
    peers.sort_by(|a, b| {
        b.last_seen_ms
            .cmp(&a.last_seen_ms)
            .then_with(|| a.ip.cmp(&b.ip))
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn read_device_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Linux PC".to_string())
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn truncate_utf8_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn encode_discovery_packet(mut pkt: DiscoveryPacket) -> Result<Vec<u8>> {
    pkt.lan_ips.truncate(8);
    let mut encoded = serde_json::to_vec(&pkt).context("serialize discovery packet")?;
    if encoded.len() <= MAX_DISCOVERY_PACKET_BYTES {
        return Ok(encoded);
    }

    if let Some(name) = pkt.device_name.as_deref() {
        pkt.device_name = Some(truncate_utf8_chars(name, 48));
    }
    if let Some(ssid) = pkt.hotspot_ssid.as_deref() {
        pkt.hotspot_ssid = Some(truncate_utf8_chars(ssid, 32));
    }
    for cap in [4usize, 2, 1, 0] {
        pkt.lan_ips.truncate(cap);
        encoded = serde_json::to_vec(&pkt).context("serialize discovery packet")?;
        if encoded.len() <= MAX_DISCOVERY_PACKET_BYTES {
            return Ok(encoded);
        }
    }

    ensure!(
        encoded.len() <= MAX_DISCOVERY_PACKET_BYTES,
        "discovery packet exceeds {MAX_DISCOVERY_PACKET_BYTES} bytes ({})",
        encoded.len()
    );
    Ok(encoded)
}

pub fn decode_discovery_packet(raw: &[u8]) -> Option<DiscoveryPacket> {
    if raw.len() > MAX_DISCOVERY_PACKET_BYTES {
        return None;
    }
    serde_json::from_slice::<DiscoveryPacket>(raw).ok()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FibTrieAddrs {
    broadcasts: Vec<Ipv4Addr>,
    locals: Vec<Ipv4Addr>,
}

fn parse_fib_trie(content: &str) -> FibTrieAddrs {
    let mut broadcasts = BTreeSet::new();
    let mut locals = BTreeSet::new();
    let mut current_ip: Option<Ipv4Addr> = None;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("|-- ") {
            current_ip = rest.trim().parse::<Ipv4Addr>().ok();
            continue;
        }
        if trimmed.starts_with("+-- ") || trimmed.ends_with(':') {
            current_ip = None;
            continue;
        }

        if let Some(ip) = current_ip {
            let mut parts = trimmed.split_whitespace();
            if parts.next() == Some("/32") {
                let _scope = parts.next();
                match parts.next() {
                    Some("BROADCAST") if !ip.is_loopback() && !ip.is_unspecified() => {
                        broadcasts.insert(ip);
                    }
                    Some("LOCAL")
                        if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() =>
                    {
                        locals.insert(ip);
                    }
                    _ => {}
                }
            }
        }
    }

    FibTrieAddrs {
        broadcasts: broadcasts.into_iter().collect(),
        locals: locals.into_iter().collect(),
    }
}

pub fn parse_proc_net_fib_trie_broadcasts(content: &str) -> Vec<Ipv4Addr> {
    parse_fib_trie(content).broadcasts
}

fn parse_proc_net_route_broadcasts(content: &str) -> Vec<Ipv4Addr> {
    let mut out = BTreeSet::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        if iface == "lo" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        // Direct subnet route: RTF_UP (0x1) without RTF_GATEWAY (0x2).
        if (flags & 0x1) == 0 || (flags & 0x2) != 0 {
            continue;
        }
        let Ok(dest_ne) = u32::from_str_radix(cols[1], 16) else {
            continue;
        };
        let Ok(mask_ne) = u32::from_str_radix(cols[7], 16) else {
            continue;
        };
        let dest_ip = Ipv4Addr::from(dest_ne.to_ne_bytes());
        let mask_ip = Ipv4Addr::from(mask_ne.to_ne_bytes());
        let host_mask = !u32::from(mask_ip);
        // Ignore /0, /31, /32 routes.
        if u32::from(mask_ip) == 0 || host_mask < 2 {
            continue;
        }
        let bcast = Ipv4Addr::from(u32::from(dest_ip) | host_mask);
        if !bcast.is_loopback() && !bcast.is_unspecified() && !bcast.is_broadcast() {
            out.insert(bcast);
        }
    }
    out.into_iter().collect()
}

fn collect_local_lan_ips() -> Vec<String> {
    let Ok(content) = std::fs::read_to_string("/proc/net/fib_trie") else {
        return Vec::new();
    };
    parse_fib_trie(&content)
        .locals
        .into_iter()
        .take(8)
        .map(|ip| ip.to_string())
        .collect()
}

fn collect_probe_targets(target_port: u16) -> Vec<SocketAddr> {
    let mut ips = BTreeSet::new();
    ips.insert(DISCOVERY_MULTICAST_V4);
    ips.insert(Ipv4Addr::BROADCAST);

    if let Ok(fib) = std::fs::read_to_string("/proc/net/fib_trie") {
        for ip in parse_proc_net_fib_trie_broadcasts(&fib) {
            ips.insert(ip);
        }
    }
    if let Ok(route) = std::fs::read_to_string("/proc/net/route") {
        for ip in parse_proc_net_route_broadcasts(&route) {
            ips.insert(ip);
        }
    }

    ips.into_iter()
        .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, target_port)))
        .collect()
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

fn validate_non_loopback_ipv4s(lan_ips: &[String]) -> Vec<Ipv4Addr> {
    lan_ips
        .iter()
        .filter_map(|raw| raw.trim().parse::<Ipv4Addr>().ok())
        .filter(|ip| {
            !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
        })
        .collect()
}

fn resolve_peer_from_packet(
    pkt: &DiscoveryPacket,
    src_addr: SocketAddr,
    default_tcp_port: u16,
) -> Option<DiscoveredLanPeer> {
    if pkt.magic != DISCOVERY_MAGIC || pkt.role != "android" {
        return None;
    }
    if pkt.kind != "discover" && pkt.kind != "announce" {
        return None;
    }

    let valid_lan_ips = validate_non_loopback_ipv4s(&pkt.lan_ips);
    let src_ip = normalize_ip(src_addr.ip());
    let ip = if !src_ip.is_unspecified() {
        src_ip.to_string()
    } else {
        valid_lan_ips.first()?.to_string()
    };

    let port = if pkt.tcp_port > 0 {
        pkt.tcp_port
    } else {
        default_tcp_port
    };

    let device_name = pkt
        .device_name
        .as_deref()
        .and_then(non_empty_trimmed);
    let paired_fp = pkt
        .paired_fp
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(|fp| fp.to_ascii_lowercase());
    let hotspot_ssid = pkt
        .hotspot_ssid
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Some(DiscoveredLanPeer {
        ip,
        port,
        device_name,
        paired_fp,
        hotspot_active: pkt.hotspot_active,
        hotspot_ssid,
        request_connect: pkt.request_connect,
        last_seen_ms: now_ms(),
    })
}

fn build_linux_packet(kind: &str, tcp_port: u16, linux_pubkey_fp: &str) -> DiscoveryPacket {
    DiscoveryPacket {
        magic: DISCOVERY_MAGIC.to_string(),
        kind: kind.to_string(),
        role: "linux".to_string(),
        tcp_port,
        device_name: Some(read_device_name()),
        pubkey_fp: non_empty_trimmed(linux_pubkey_fp),
        paired_fp: None,
        lan_ips: collect_local_lan_ips(),
        hotspot_active: false,
        hotspot_ssid: None,
        request_connect: false,
        ts_ms: now_ms(),
    }
}

fn bind_discovery_std_socket(discovery_port: u16) -> std::io::Result<std::net::UdpSocket> {
    let sock = match std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, discovery_port)) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::AddrInUse && discovery_port != 0 => {
            warn!(
                port = discovery_port,
                error = %err,
                "LAN discovery UDP port already in use; falling back to ephemeral port for outbound probes"
            );
            std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
        }
        Err(err) => return Err(err),
    };

    if let Err(err) = sock.set_broadcast(true) {
        debug!(error = %err, "failed to enable SO_BROADCAST on LAN discovery socket");
    }
    let _ = sock.set_multicast_ttl_v4(1);
    sock.set_nonblocking(true)?;

    if let Err(err) = sock.join_multicast_v4(&DISCOVERY_MULTICAST_V4, &Ipv4Addr::UNSPECIFIED) {
        debug!(error = %err, "best-effort multicast join on 0.0.0.0 failed");
    }
    if let Ok(fib) = std::fs::read_to_string("/proc/net/fib_trie") {
        for iface_ip in parse_fib_trie(&fib).locals {
            let _ = sock.join_multicast_v4(&DISCOVERY_MULTICAST_V4, &iface_ip);
        }
    }

    Ok(sock)
}

async fn send_discover_burst(socket: &UdpSocket, target_port: u16, tcp_port: u16, pubkey_fp: &str) {
    if target_port == 0 {
        return;
    }
    let pkt = build_linux_packet("discover", tcp_port, pubkey_fp);
    let payload = match encode_discovery_packet(pkt) {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(error = %err, "failed to encode LAN discovery probe packet");
            return;
        }
    };

    for target in collect_probe_targets(target_port) {
        if let Err(err) = socket.send_to(&payload, target).await {
            debug!(%target, error = %err, "LAN discovery UDP probe send failed");
        }
    }
}

pub fn spawn_lan_discovery_service(
    discovery_port: u16,
    tcp_port: u16,
    linux_pubkey_fp: String,
    event_tx: mpsc::Sender<DiscoveredLanPeer>,
    mut shutdown: watch::Receiver<bool>,
) -> (LanDiscoveryHandle, JoinHandle<()>) {
    let cache: Arc<RwLock<HashMap<String, CachedPeerEntry>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let (probe_tx, mut probe_rx) = mpsc::channel::<()>(PROBE_CHANNEL_CAPACITY);

    let std_sock = match bind_discovery_std_socket(discovery_port) {
        Ok(sock) => Some(sock),
        Err(err) => {
            warn!(port = discovery_port, error = %err, "failed to bind LAN discovery UDP socket");
            None
        }
    };

    let local_addr = std_sock.as_ref().and_then(|s| s.local_addr().ok());
    let bound_port = local_addr.map(|a| a.port()).unwrap_or(0);
    let target_port = if discovery_port != 0 {
        discovery_port
    } else {
        bound_port
    };

    let handle = LanDiscoveryHandle {
        cache: Arc::clone(&cache),
        probe_tx,
        local_addr,
    };

    let join = tokio::spawn(async move {
        let Some(std_sock) = std_sock else {
            return;
        };
        let socket = match UdpSocket::from_std(std_sock) {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to register LAN discovery socket with tokio");
                return;
            }
        };

        info!(?local_addr, target_port, "LAN UDP discovery service started");
        let mut buf = [0u8; MAX_DISCOVERY_PACKET_BYTES + 256];

        loop {
            if *shutdown.borrow() {
                break;
            }

            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                maybe_probe = probe_rx.recv() => {
                    let Some(()) = maybe_probe else {
                        break;
                    };
                    while probe_rx.try_recv().is_ok() {}
                    send_discover_burst(&socket, target_port, tcp_port, &linux_pubkey_fp).await;
                }
                recv_res = socket.recv_from(&mut buf) => {
                    match recv_res {
                        Ok((len, src_addr)) => {
                            let Some(pkt) = decode_discovery_packet(&buf[..len]) else {
                                continue;
                            };
                            let Some(peer) = resolve_peer_from_packet(&pkt, src_addr, tcp_port) else {
                                continue;
                            };

                            let is_discover = pkt.kind == "discover";
                            {
                                let mut guard = cache.write().await;
                                guard.insert(
                                    peer.ip.clone(),
                                    CachedPeerEntry {
                                        peer: peer.clone(),
                                        seen_at: Instant::now(),
                                    },
                                );
                            }
                            let _ = event_tx.try_send(peer);

                            if is_discover {
                                let reply = build_linux_packet("announce", tcp_port, &linux_pubkey_fp);
                                if let Ok(encoded) = encode_discovery_packet(reply)
                                    && let Err(err) = socket.send_to(&encoded, src_addr).await
                                {
                                    debug!(%src_addr, error = %err, "failed to unicast LAN discovery announce");
                                }
                            }
                        }
                        Err(err) => {
                            debug!(error = %err, "LAN discovery recv_from error");
                        }
                    }
                }
            }
        }

        debug!("LAN UDP discovery service stopped");
    });

    (handle, join)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pubkey_fingerprint_is_32_lowercase_hex_chars() {
        let key = [0x42u8; 32];
        let fp = pubkey_fingerprint_hex(&key);
        assert_eq!(fp.len(), 32);
        assert!(fp.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));

        let expected_digest = digest(&SHA256, &key);
        assert_eq!(fp, hex::encode(&expected_digest.as_ref()[..16]));
        assert_ne!(fp, pubkey_fingerprint_hex(&[0x43u8; 32]));
    }

    #[test]
    fn discovery_packet_roundtrip_and_size_limit() {
        let pkt = DiscoveryPacket {
            magic: DISCOVERY_MAGIC.to_string(),
            kind: "announce".to_string(),
            role: "android".to_string(),
            tcp_port: 55777,
            device_name: Some("Pixel 9 Pro".to_string()),
            pubkey_fp: Some("0123456789abcdef0123456789abcdef".to_string()),
            paired_fp: Some("fedcba9876543210fedcba9876543210".to_string()),
            lan_ips: vec!["192.168.1.45".to_string()],
            hotspot_active: true,
            hotspot_ssid: Some("PixelHotspot".to_string()),
            request_connect: true,
            ts_ms: 1_732_376_000_000,
        };

        let bytes = encode_discovery_packet(pkt.clone()).unwrap();
        assert!(bytes.len() <= MAX_DISCOVERY_PACKET_BYTES);
        let decoded = decode_discovery_packet(&bytes).expect("valid packet should decode");
        assert_eq!(decoded, pkt);

        // Oversized packets > 1024 bytes are rejected on decode, and outgoing packets clamp safely.
        let oversized_raw = vec![b' '; MAX_DISCOVERY_PACKET_BYTES + 1];
        assert!(decode_discovery_packet(&oversized_raw).is_none());

        let huge_pkt = DiscoveryPacket {
            device_name: Some("X".repeat(1200)),
            lan_ips: (1..=20).map(|i| format!("192.168.1.{i}")).collect(),
            ..pkt
        };
        let clamped = encode_discovery_packet(huge_pkt).unwrap();
        assert!(clamped.len() <= MAX_DISCOVERY_PACKET_BYTES);
        assert!(decode_discovery_packet(&clamped).is_some());
    }

    #[test]
    fn parses_proc_net_fib_trie_broadcasts_and_excludes_loopback() {
        let sample = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
        |-- 127.255.255.255
           /32 link BROADCAST
     +-- 192.168.1.0/24 2 0 2
        |-- 192.168.1.45
           /32 host LOCAL
        |-- 192.168.1.255
           /32 link BROADCAST
     +-- 10.42.0.0/24 2 0 2
        |-- 10.42.0.1
           /32 host LOCAL
        |-- 10.42.0.255
           /32 host BROADCAST
Local:
  +-- 127.0.0.0/8 2 0 2
     |-- 127.255.255.255
        /32 link BROADCAST
  +-- 192.168.1.0/24 2 0 2
     |-- 192.168.1.255
        /32 link BROADCAST
";
        let bcasts = parse_proc_net_fib_trie_broadcasts(sample);
        assert_eq!(
            bcasts,
            vec![
                Ipv4Addr::new(10, 42, 0, 255),
                Ipv4Addr::new(192, 168, 1, 255),
            ]
        );
    }

    #[tokio::test]
    async fn udp_loopback_roundtrip_updates_cache_events_and_replies_announce() {
        let linux_fp = pubkey_fingerprint_hex(&[0x11; 32]);
        let android_paired_fp = linux_fp.clone();
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (handle, join) = spawn_lan_discovery_service(
            0,
            55777,
            linux_fp.clone(),
            event_tx,
            shutdown_rx,
        );
        let service_addr = handle.local_addr().expect("discovery socket bound");
        let service_dest = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            service_addr.port(),
        ));

        let peer_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let android_discover = DiscoveryPacket {
            magic: DISCOVERY_MAGIC.to_string(),
            kind: "discover".to_string(),
            role: "android".to_string(),
            tcp_port: 55777,
            device_name: Some("Pixel 8".to_string()),
            pubkey_fp: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            paired_fp: Some(android_paired_fp.clone()),
            lan_ips: vec!["192.168.1.77".to_string()],
            hotspot_active: false,
            hotspot_ssid: None,
            request_connect: true,
            ts_ms: 1_732_376_000_000,
        };
        let bytes = encode_discovery_packet(android_discover).unwrap();
        peer_sock.send_to(&bytes, service_dest).await.unwrap();

        // Service must reply unicast with an announce packet from role=linux.
        let mut recv_buf = [0u8; 1024];
        let (n, _from) = tokio::time::timeout(Duration::from_secs(2), peer_sock.recv_from(&mut recv_buf))
            .await
            .expect("timed out waiting for announce reply")
            .unwrap();
        let reply = decode_discovery_packet(&recv_buf[..n]).expect("valid announce json");
        assert_eq!(reply.magic, DISCOVERY_MAGIC);
        assert_eq!(reply.kind, "announce");
        assert_eq!(reply.role, "linux");
        assert_eq!(reply.tcp_port, 55777);
        assert_eq!(reply.pubkey_fp.as_deref(), Some(linux_fp.as_str()));
        assert!(reply.device_name.as_deref().is_some_and(|s| !s.is_empty()));

        // Service must notify event_tx and cache the peer deduplicated by IP.
        let evt = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("timed out waiting for event_tx")
            .expect("event channel open");
        assert_eq!(evt.ip, "127.0.0.1");
        assert_eq!(evt.port, 55777);
        assert_eq!(evt.device_name.as_deref(), Some("Pixel 8"));
        assert_eq!(evt.paired_fp.as_deref(), Some(android_paired_fp.as_str()));
        assert!(evt.request_connect);

        let cached = handle.cached_peers(Duration::from_secs(5)).await;
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].ip, "127.0.0.1");

        // probe_once should fire the 2-probe burst and accumulate any response arriving in window.
        let peer_sock_clone = Arc::new(peer_sock);
        let sender_sock = Arc::clone(&peer_sock_clone);
        let responder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let announce = DiscoveryPacket {
                magic: DISCOVERY_MAGIC.to_string(),
                kind: "announce".to_string(),
                role: "android".to_string(),
                tcp_port: 55779,
                device_name: Some("Pixel 8 Pro".to_string()),
                pubkey_fp: None,
                paired_fp: Some(android_paired_fp),
                lan_ips: vec!["192.168.1.78".to_string()],
                hotspot_active: true,
                hotspot_ssid: Some("PixelAP".to_string()),
                request_connect: false,
                ts_ms: 1_732_376_001_000,
            };
            let raw = encode_discovery_packet(announce).unwrap();
            sender_sock.send_to(&raw, service_dest).await.unwrap();
        });

        let probed = handle.probe_once(Duration::from_millis(380)).await;
        responder.await.unwrap();
        assert_eq!(probed.len(), 1);
        assert_eq!(probed[0].port, 55779);
        assert_eq!(probed[0].device_name.as_deref(), Some("Pixel 8 Pro"));
        assert!(probed[0].hotspot_active);
        assert_eq!(probed[0].hotspot_ssid.as_deref(), Some("PixelAP"));

        handle.trigger_probe();
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), join)
            .await
            .expect("discovery task did not shut down cleanly")
            .unwrap();
    }
}

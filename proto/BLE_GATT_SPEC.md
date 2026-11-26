# Controid BLE Out-of-Band GATT Specification

## 1. GATT Service & Characteristics

- **Service UUID**: `0000a001-0000-1000-8000-00805f9b34fb`
- **Characteristic `STATE_TRIGGER`**: `0000b001-0000-1000-8000-00805f9b34fb`
  - Properties: `READ | WRITE | WRITE_NO_RESPONSE`
  - Payload (Write): `[cmd: u8, signature_or_tag...]` or `[0x01]` (start hotspot), `[0x00]` (stop hotspot) after `AUTH_CHALLENGE`.
- **Characteristic `AUTH_CHALLENGE`**: `0000b002-0000-1000-8000-00805f9b34fb`
  - Properties: `READ | WRITE`
  - Payload (Read): 16-byte random nonce issued by Android GATT server.
  - Payload (Write): 64-byte Ed25519 signature of the 16-byte nonce (or paired challenge response) to prevent replay attacks.
- **Characteristic `LINK_STATUS`**: `0000b003-0000-1000-8000-00805f9b34fb`
  - Properties: `READ | NOTIFY`
  - Payload (1 byte):
    - `0x00`: `IDLE`
    - `0x01`: `STARTING`
    - `0x02`: `ACTIVE` (Hotspot operational; Linux disconnects BLE immediately and connects via NetworkManager)
    - `0x80`: `ERR_UNKNOWN`
    - `0x81`: `ERR_SHIZUKU_UNAVAILABLE`
    - `0x82`: `ERR_PROVISIONING_FAILED`
    - `0x83`: `ERR_WIFI_HARDWARE`
    - `0x84`: `ERR_ASSOCIATION_TIMEOUT`
- **Characteristic `NETWORK_INFO`**: `0000b004-0000-1000-8000-00805f9b34fb` (optional, backward-compatible)
  - Properties: `READ` (requires `AUTH_CHALLENGE` authentication on the active GATT link)
  - Payload (Read): UTF-8 JSON object describing Android's current LAN and SoftAP network state:
    ```json
    {
      "lan_ip": "192.168.1.45",
      "ap_ip": "192.168.43.1",
      "vpn_ip": "100.64.12.34",
      "port": 55777,
      "wifi": true,
      "ap": false,
      "ssid": "AndroidAP_1234"
    }
    ```
  - Fields (all optional / defaultable):
    - `lan_ip`: Android station IPv4 address on the local LAN (`""` if not connected to Wi-Fi).
    - `ap_ip`: Android SoftAP / hotspot gateway IPv4 address (`""` while AP is inactive or still bringing up IPv4).
    - `vpn_ip`: Android active VPN / overlay interface IPv4 address (e.g., Tailscale `100.x` or WireGuard `tun`/`wg`; `""` if no VPN interface is active).
    - `port`: Controid TCP listening port on Android (`u16`, typically `55777`).
    - `wifi`: `true` if Android Wi-Fi station interface is connected.
    - `ap`: `true` if Android SoftAP / hotspot is currently active.
    - `ssid`: Active SoftAP SSID (`""` if unavailable).

## 2. Coexistence & Connection Lifecycle

1. Android MUST prefer 5 GHz (`AP_BAND_5GHZ`) when starting hotspot to eliminate 2.4 GHz RF contention with Bluetooth HID.
2. Linux attempts direct connection to persisted MAC (2s timeout). On failure, falls back to discovery filtered by `SERVICE_UUID` and updates `config.toml` MAC.
3. For out-of-band LAN probing, Linux may connect BLE, complete `AUTH_CHALLENGE`, and read `NETWORK_INFO` without writing `STATE_TRIGGER` (`probe_network_info`).
4. When triggering hotspot, upon receiving `LINK_STATUS == 0x02` (`ACTIVE`), Linux reads `NETWORK_INFO` (retrying once after 300 ms if `ap_ip` is still empty) to obtain the active `ap_ip` and `ssid`, then disconnects GATT before starting the Wi-Fi / TCP handshake.
5. On BLE teardown, Linux prefers `org.bluez.Bearer.LE1.Disconnect` and MUST NOT call `org.bluez.Device1.Disconnect` on paired/bonded or HID/BR-EDR devices (`org.bluez.Input1`, `org.bluez.MediaControl1`, UUID `0x1124`) so Bluetooth HID peripherals remain connected.
6. Passive BlueZ `org.bluez.Device1` `Connected=true` wake trigger uses a 30s trailing-edge debounce cooldown.

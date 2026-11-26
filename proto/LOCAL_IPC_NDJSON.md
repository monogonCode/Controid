# Controid Local Unix Socket IPC (NDJSON)

Socket Path: `${XDG_RUNTIME_DIR}/controid/daemon.sock` (fallback `/run/user/${UID}/controid/daemon.sock`)
Permissions: `0600` (`S_IRUSR | S_IWUSR`)
Framing: Single-line UTF-8 JSON terminated by `\n` (`0x0A`). Max line length: `65536` bytes (`64 KB`).

## 1. Requests (`CLI/Tray -> Daemon`)

```json
{"id": 1, "method": "hotspot.enable", "params": {}}
{"id": 2, "method": "hotspot.disable", "params": {}}
{"id": 3, "method": "device.status", "params": {}}
{"id": 4, "method": "clipboard.send", "params": {"mime": "text/plain", "data": "Hello"}}
{"id": 5, "method": "stream.start", "params": {"max_fps": 60, "bitrate_mbps": 8}}
{"id": 6, "method": "stream.stop", "params": {}}
{"id": 7, "method": "connection.resume", "params": {}}
{"id": 8, "method": "pair.discover", "params": {"timeout_secs": 10}}
{"id": 9, "method": "events.subscribe", "params": {}}
{"id": 10, "method": "lan.discover", "params": {"timeout_secs": 3}}
{"id": 11, "method": "notifications.list", "params": {}}
{"id": 12, "method": "notifications.dismiss", "params": {"key": "0|com.example|1|null|1000"}}
{"id": 13, "method": "notifications.reply", "params": {"key": "0|com.example|1|null|1000", "text": "On my way"}}
{"id": 14, "method": "notifications.action", "params": {"key": "0|com.example|1|null|1000", "action_id": "mark_read"}}
{"id": 15, "method": "handoff.open", "params": {"url": "https://example.com", "title": null}}
{"id": 16, "method": "device.find_phone", "params": {"active": true, "duration_secs": 15}}
{"id": 17, "method": "phone.media_status", "params": {}}
{"id": 18, "method": "phone.media_control", "params": {"action": "play_pause"}}
{"id": 19, "method": "file.send", "params": {"path": "/home/user/photo.jpg"}}
{"id": 20, "method": "file.transfers", "params": {}}
{"id": 21, "method": "remote.input", "params": {"kind": "pointer", "action": 1, "buttons": 1, "x_norm": 32768, "y_norm": 32768, "vscroll": 0}}
{"id": 22, "method": "remote.input", "params": {"kind": "key", "action": 0, "keycode": 66, "metastate": 0, "repeat": 0}}
{"id": 23, "method": "remote.input", "params": {"kind": "text", "text": "a"}}
{"id": 24, "method": "remote.type", "params": {"text": "Hello from PC"}}
```

## 2. Responses (`Daemon -> Requester`)

```json
{"id": 1, "result": {"status": "starting"}, "error": null}
{"id": 3, "result": {"state": "connected", "battery": 85, "charging": false, "tethering": false, "hid_connected": true, "transport": "lan", "peer_ip": "192.168.1.45", "encrypted": true}, "error": null}
{"id": 4, "result": null, "error": {"code": 5001, "message": "Device not connected"}}
{"id": 10, "result": {"devices": [{"name": "Android", "ip": "192.168.1.45"}]}, "error": null}
{"id": 11, "result": {"notifications": [{"key": "0|com.example|1|null|1000", "package": "com.example", "app_name": "Messages", "title": "Alex", "text": "Hello!", "sub_text": "", "timestamp_ms": 1732380000000, "clearable": true, "can_reply": true, "reply_label": "Reply", "actions": [{"id": "mark_read", "label": "Mark read"}]}]}, "error": null}
{"id": 12, "result": {"ok": true}, "error": null}
{"id": 13, "result": {"ok": true}, "error": null}
{"id": 14, "result": {"ok": true}, "error": null}
{"id": 15, "result": {"ok": true}, "error": null}
{"id": 16, "result": {"active": true}, "error": null}
{"id": 17, "result": {"playing": true, "title": "Track", "artist": "Artist", "album": "Album", "app": "Spotify", "volume_pct": 65, "muted": false}, "error": null}
{"id": 18, "result": {"ok": true}, "error": null}
{"id": 19, "result": {"transfer_id": "tx-1", "name": "photo.jpg", "size": 12345}, "error": null}
{"id": 20, "result": {"transfers": [{"id": "tx-1", "direction": "outbound", "name": "photo.jpg", "mime": "image/jpeg", "size": 12345, "transferred": 12345, "state": "completed", "path": "/home/user/photo.jpg", "error": null}]}, "error": null}
{"id": 21, "result": {"ok": true}, "error": null}
{"id": 24, "result": {"ok": true}, "error": null}
```

- `phone.media_control`: `params.action` accepts `"play_pause" | "next" | "prev" | "volume_up" | "volume_down" | "mute"`.
- `file.transfers`: `direction` is `"inbound" | "outbound"`; `state` is `"transferring" | "completed" | "failed" | "aborted"`.
- `remote.input`:
  - `kind: "pointer"`: `action` `0=hover_move, 1=button_down, 2=button_up, 3=scroll`; `buttons` bitmask `1=Left, 2=Right, 4=Middle`; `x_norm`/`y_norm` `0..65535`; `vscroll` `-127..127`.
  - `kind: "key"`: `action` `0|1` (down|up), `keycode` `u16`, `metastate` `u32`, `repeat` `u8`.
  - `kind: "text"`: `text` UTF-8 string.

## 3. Telemetry Broadcast Events (`Daemon -> Subscribers`)

```json
{"event": "link.state_changed", "data": {"state": "connected", "ssid": "AndroidAP", "transport": "lan", "peer_ip": "192.168.1.45", "encrypted": true}}
{"event": "error.tethering", "data": {"code": "0x82", "message": "Carrier Provisioning Failed"}}
{"event": "clipboard.received", "data": {"mime": "text/plain", "bytes": 42}}
{"event": "stream.state", "data": {"active": true, "width": 1080, "height": 2400}}
{"event": "notification.posted", "data": {"key": "0|com.example|1|null|1000", "package": "com.example", "app_name": "Messages", "title": "Alex", "text": "Hello!", "sub_text": "", "timestamp_ms": 1732380000000, "clearable": true, "can_reply": true, "reply_label": "Reply", "actions": [{"id": "mark_read", "label": "Mark read"}]}}
{"event": "notification.removed", "data": {"key": "0|com.example|1|null|1000"}}
{"event": "notification.snapshot", "data": {"notifications": []}}
{"event": "handoff.received", "data": {"url": "https://example.com", "title": "Example", "opened": true}}
{"event": "phone.media_changed", "data": {"playing": true, "title": "Track", "artist": "Artist", "album": "Album", "app": "Spotify", "volume_pct": 65, "muted": false}}
{"event": "device.find_phone_state", "data": {"active": true}}
{"event": "file.transfer_progress", "data": {"id": "tx-1", "direction": "inbound", "name": "doc.pdf", "mime": "application/pdf", "size": 204800, "transferred": 102400, "state": "transferring", "path": "/home/user/Downloads/Controid/doc.pdf", "error": null}}
{"event": "file.received", "data": {"id": "tx-1", "name": "doc.pdf", "mime": "application/pdf", "size": 204800, "path": "/home/user/Downloads/Controid/doc.pdf"}}
{"event": "otp.detected", "data": {"code": "482913", "app_name": "Messages", "package": "com.google.android.apps.messaging", "copied": true}}
{"event": "media.pc_auto_paused", "data": {"players": ["spotify"], "reason": "phone_media_playing"}}
```

## 4. Configuration (`config.get` / `config.set`)

Keys under `[network]` in `~/.config/controid/config.toml` and `config.get` / `config.set` payloads:

- `connection_mode`: `"auto" | "lan" | "hotspot"` (default `"auto"`)
- `discovery_port`: `u16` UDP LAN discovery port (default `55778`)
- `auto_connect_lan`: `bool` (default `true`)
- `auto_hotspot`: `bool` (default `false`)
- `require_encryption`: `bool` (default `true`; requires E2E AES-256-GCM session encryption)

Keys under `[continuity]` in `~/.config/controid/config.toml` and `config.get` / `config.set` payloads:

- `notifications_enabled`: `bool` (default `true`)
- `auto_open_handoff_urls`: `bool` (default `true`)
- `sync_phone_media`: `bool` (default `true`)
- `downloads_dir`: `string` local folder for incoming quick files (default `"~/Downloads/Controid"`)
- `auto_copy_otp`: `bool` (default `true`; auto-copy 2FA OTP codes from phone notifications)
- `auto_pause_pc_media`: `bool` (default `true`; pause PC MPRIS media when phone starts playing)
- `battery_alerts`: `bool` (default `true`; desktop alerts at ≤15% and 100% phone battery)

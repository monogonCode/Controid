# Controid Binary Multiplexed Protocol Specification (v1.0)

Transport: Oriented TCP stream, Big-Endian (Network Byte Order).
Default Port: `55777` (over Wi-Fi Hotspot gateway, typically `192.168.43.1`).

## 1. Fixed Header (12 Bytes)

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|   MAGIC (0xAA)|   CHANNEL_ID  |          STREAM_ID            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          FLAGS (16-bit)       |        PAYLOAD_LENGTH         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        SEQUENCE_NUMBER                        |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        PAYLOAD_BYTES ...                      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- `MAGIC` (`u8`): `0xAA`. Any mismatch MUST fail fast and close/reset the TCP socket immediately.
- `CHANNEL_ID` (`u8`):
  - `0x00`: `CTRL` (Control, Heartbeat, Credits, L7 Auth, Stream Lifecycle, Status)
  - `0x01`: `CLIP_META` (Clipboard UTF-8 text <= 32 KB / metadata)
  - `0x02`: `CLIP_DATA` (Massive clipboard payloads / files in <= 16 KB chunks)
  - `0x03`: `MEDIA_STREAM` (Raw Annex-B H.264/H.265 NAL stream)
  - `0x04`: `INPUT_FALLBACK` (Fallback pointer/key/scroll events for `/dev/uinput`)
  - `0x05`: `REMOTE_INPUT` (Desktop -> Android remote pointer/key events)
  - `0x06`: `FILES` (Phone filesystem browse & pull RPC)
  - `0x07`: `DOCK` (Android Phone Dock <-> Linux Desktop app catalog, icons, runtime state & launch/workspace/media control)
  - `0x08`: `CONTINUITY` (Notification mirroring, URL/text handoff, phone media state/control & Find My Phone)
  - `0x09`: `FILE_DROP` (Desktop -> Android drag-and-drop file transfer)
- `STREAM_ID` (`u16` BE): Transaction/stream identifier (`0` reserved for stateless `CTRL` frames on `CHANNEL_CTRL = 0x00`). Active multi-frame streams are keyed by the composite `(channel_id, stream_id)` tuple so concurrent streams across independent channels (e.g., `CLIP_DATA`, `MEDIA_STREAM`, `FILES`, `DOCK`, `CONTINUITY`, `FILE_DROP`) never collide or tombstone each other.
- `FLAGS` (`u16` BE):
  - `0x0001`: `START` (First chunk; payload begins with `total_len: u64 BE` + `mime_len: u16 BE` + `mime_utf8` + initial data)
  - `0x0002`: `END` (Final chunk; triggers commit)
  - `0x0004`: `ABORT` (Abort stream; purge buffers and spool files; tombstone `(channel_id, stream_id)` for 5-10s)
  - `0x0008`: `URGENT` (High priority out-of-band flag)
  - `0x0010`: `ACK_REQ` (Explicit `ACK` requested on `CTRL`)
  - Bits 5..15: Reserved (`0`)
- `PAYLOAD_LENGTH` (`u16` BE): Strict cap `16384` bytes (`16 KB`). Frames declaring `> 16384` MUST close the connection before heap allocation.
- `SEQUENCE_NUMBER` (`u32` BE): Monotonic per `(channel_id, stream_id)`, starting at `0` on `START`. Out-of-order sequence aborts only the affected `(channel_id, stream_id)`.

## 2. Control Channel (`0x00`) Messages

First byte of payload is `MSG_TYPE` (`u8`):

- `0x01` `CREDIT_GRANT` (8 bytes): `[0x01, target_channel: u8, credits_granted: u16 BE, cumulative_bytes_consumed: u32 BE]`
  - Initial static window: `64` credits (`1 MB` at `16 KB` per chunk).
  - Threshold to grant: `512 KB` (`32` chunks consumed).
- `0x02` `HEARTBEAT` (8 bytes): `[0x02, sub_type: u8 (0x01=Ping, 0x02=Pong), reserved: u16, timestamp_ms: u32 BE]`
  - Emitted every `5s` when idle. Stream capture watchdog aborts if silent for `5s`.
- `0x03` `AUTH_CHALLENGE` (33 bytes): `[0x03, nonce: 32 bytes]` (v1 legacy; Android -> Linux immediately on TCP accept)
- `0x04` `AUTH_RESPONSE` (97 bytes): `[0x04, pubkey: 32 bytes, signature: 64 bytes]` (v1 legacy Ed25519 signature over `nonce`)
- `0x05` `AUTH_RESULT` (2 bytes): `[0x05, status: u8 (0x00=OK, 0x01=REJECTED)]` (v1 legacy)
- `0x06` `AUTH_SERVER_HELLO` (98 bytes): `[0x06, server_nonce: 32, server_ephemeral_pubkey: 65]` (v2 Server -> Client; `server_ephemeral_pubkey` is an uncompressed SEC1 NIST P-256 point `0x04 || X(32 BE) || Y(32 BE)`)
- `0x07` `AUTH_CLIENT_FINISH` (194 bytes): `[0x07, client_nonce: 32, client_ephemeral_pubkey: 65, client_pubkey: 32, client_signature: 64]` (v2 Client -> Server; `client_ephemeral_pubkey` is an uncompressed SEC1 P-256 point)
- `0x08` `AUTH_SERVER_FINISH` (v2 Server -> Client):
  - Rejected (2 bytes): `[0x08, 0x01]` (`AUTH_REJECTED`)
  - OK (130 bytes): `[0x08, 0x00, server_pubkey: 32, server_signature: 64, server_verify_mac: 32]` (`AUTH_OK`)
- `0x10` `STREAM_REQ` (5 bytes): `[0x10, max_fps: u16 BE, bitrate_mbps: u8, codec: u8 (0x01=H264, 0x02=H265)]`
- `0x11` `STREAM_ACK` (6 bytes): `[0x11, status: u8 (0x00=OK, else err), width: u16 BE, height: u16 BE]`
- `0x12` `STREAM_STOP` (1 byte): `[0x12]`
- `0x13` `STREAM_STOPPED` (1 byte): `[0x13]`
- `0x14` `STREAM_KEYFRAME_REQ` (1 byte): `[0x14]` (Requests an immediate IDR/keyframe from the active video stream producer)
- `0x20` `ACK` (7 bytes): `[0x20, stream_id: u16 BE, sequence_number: u32 BE]`
- `0x30` `DEVICE_STATUS` (5 bytes): `[0x30, battery_pct: u8, charging: u8, tethering: u8, hid_connected: u8]`

### 2.1 Mutual-Auth ECDH Handshake & Encrypted Record Framing (`v2`)

1. **Handshake Transcript & Signatures**:
   - `PROTO_LABEL = "CONTROID-L7-V2-P256-AES256GCM"` (29 bytes)
   - `CLIENT_AUTH_CONTEXT = "controid-v2-client-auth"` (23 bytes)
   - `SERVER_AUTH_CONTEXT = "controid-v2-server-auth"` (23 bytes)
   - Server sends `0x06 AUTH_SERVER_HELLO` in plaintext (`0xAA` framing).
   - Client validates `server_ephemeral_pubkey.len() == 65 && server_ephemeral_pubkey[0] == 0x04` and computes:
     - `transcript_c = SHA-256(PROTO_LABEL || server_nonce(32) || server_ephemeral_pubkey(65) || client_nonce(32) || client_ephemeral_pubkey(65))` (32 bytes)
     - `client_auth_sign_payload = CLIENT_AUTH_CONTEXT || transcript_c` (55 bytes)
   - Client signs `client_auth_sign_payload` with its Ed25519 identity key and sends `0x07 AUTH_CLIENT_FINISH` in plaintext (`0xAA` framing).
   - Server validates `client_ephemeral_pubkey` (`len == 65 && byte[0] == 0x04`), checks client trust & Ed25519 `client_signature` over `client_auth_sign_payload`, and computes:
     - `transcript_full = SHA-256(PROTO_LABEL || server_nonce(32) || server_ephemeral_pubkey(65) || client_nonce(32) || client_ephemeral_pubkey(65) || client_pubkey(32) || server_pubkey(32))` (32 bytes)
     - `server_auth_sign_payload = SERVER_AUTH_CONTEXT || transcript_full` (55 bytes)
     - `shared_secret (32)` = ECDH P-256 raw X-coordinate via `agreement::ECDH_P256`
   - Key derivation via `HKDF-SHA256` (`salt = transcript_full`, `ikm = shared_secret`):
     - `c2s_key` (32 bytes): `info = "controid-v2-c2s-key"`
     - `s2c_key` (32 bytes): `info = "controid-v2-s2c-key"`
     - `c2s_iv` (12 bytes): `info = "controid-v2-c2s-iv"`
     - `s2c_iv` (12 bytes): `info = "controid-v2-s2c-iv"`
     - `server_verify_mac` (32 bytes): `info = "controid-v2-server-mac"`
   - Server sends `0x08 AUTH_SERVER_FINISH` in plaintext (`0xAA` framing) with `server_signature = Ed25519(server_auth_sign_payload)` and `server_verify_mac`.
   - Client verifies `server_pubkey`, `server_signature`, and `server_verify_mac` in constant time. Upon `AUTH_OK`, both peers switch their codecs to encrypted mode immediately for all subsequent records.

2. **Encrypted Wire Record (`0xAB`, AES-256-GCM)**:
   ```text
   [ENCRYPTED_MAGIC_BYTE (0xAB), ct_len_hi: u8, ct_len_lo: u8, ciphertext_and_tag (ct_len bytes)]
   ```
   - Plaintext inside each record is an entire v1 frame (`12-byte 0xAA header || payload`), so `ct_len = plaintext.len() + 16` (`GCM_TAG_LEN = 16`).
   - Length bounds enforced before allocation: `MIN_ENCRYPTED_LEN = 28` (`12 + 16`) and `MAX_ENCRYPTED_LEN = 16412` (`12 + 16384 + 16`).
   - Decrypted plaintext MUST validate inner `MAGIC = 0xAA` and satisfy `plaintext.len() == 12 + payload_len` (no trailing bytes).
   - Once encryption is active, plaintext `0xAA` frames MUST be rejected immediately.
   - Directional keys & IVs: client encrypts with `(c2s_key, c2s_iv)` and decrypts with `(s2c_key, s2c_iv)`; server encrypts with `(s2c_key, s2c_iv)` and decrypts with `(c2s_key, c2s_iv)`.
   - Per-direction `counter: u64` starts at `0` and increments by `1` per record; connections MUST fail cleanly before reaching `counter == u64::MAX`.
   - Nonce (12 bytes): `base_iv XOR [0, 0, 0, 0, counter_u64_be(8)]`.
   - AAD (11 bytes): `[0xAB, ct_len_hi, ct_len_lo, counter_u64_be(8)]`.

## 3. Clipboard Threshold & Composite Echo Hash

- RAM Threshold: `32 MiB` (`33554432` bytes). Payloads `<= 32 MiB` buffer in RAM; `> 32 MiB` spool directly to temp disk files in `16 KB` chunks (hard cap `512 MiB`).
- Echo Suppression (`2s` TTL):
  - Text: `SHA-256(utf8_bytes)`
  - Binary/Image: `SHA-256(total_len_u64_be || first_1024_bytes || last_1024_bytes)`

## 4. Fallback Input (`0x04`) Binary Events

- `0x01` `MOUSE_REL`: `[0x01, dx: i16 BE, dy: i16 BE, wheel: i8]`
- `0x02` `MOUSE_BTN`: `[0x02, button: u8 (1=Left,2=Right,3=Middle), pressed: u8]`
- `0x03` `KEY_EVENT`: `[0x03, linux_keycode: u16 BE, pressed: u8]`

### 4.1 Remote Input Channel (`0x05`) Binary Events

- `0x01` `REMOTE_TOUCH` (8 bytes): `[0x01, action: u8, pointer_id: u8, buttons: u8, x_norm: u16 BE, y_norm: u16 BE]`
- `0x02` `REMOTE_SCROLL` (9 bytes): `[0x02, x_norm: u16 BE, y_norm: u16 BE, h_scroll: i16 BE, v_scroll: i16 BE]`
- `0x03` `REMOTE_KEY` (10 bytes): `[0x03, action: u8, keycode: u16 BE, metastate: u32 BE, repeat: u16 BE]`
- `0x04` `REMOTE_TEXT` (1..=1025 bytes): `[0x04, utf8_bytes...]` (`<= 1024` UTF-8 bytes)
- `0x05` `REMOTE_POINTER` (8 bytes): `[0x05, action: u8, buttons: u8, x_norm: u16 BE, y_norm: u16 BE, vscroll: i8]`
  - `action` values (`> 3` MUST be rejected as invalid):
    - `0`: `HOVER_MOVE`
    - `1`: `BUTTON_DOWN`
    - `2`: `BUTTON_UP`
    - `3`: `SCROLL`
  - `buttons`: bitmask of active pointer buttons.
  - `x_norm`, `y_norm`: normalized pointer coordinates (`0..=65535`).
  - `vscroll`: signed vertical scroll wheel delta (`i8`).

## 5. Phone Dock Channel (`0x07`) Messages

Messages larger than `16 KB` (such as `DOCK_SNAPSHOT` and `DOCK_ICON_RESP`) use standard `START`/`END` multi-frame stream reassembly (Dock assigns `STREAM_ID` in `0x8001..=0xFFFE`). First byte of reassembled payload is `DOCK_OP` (`u8`):

### Android -> Linux Requests
- `0x01` `DOCK_LIST_REQ`: `[0x01, json_utf8({"force_refresh": bool})]`
- `0x02` `DOCK_ICON_REQ`: `[0x02, json_utf8({"ids": [...], "size": u32})]`
- `0x03` `DOCK_LAUNCH_REQ`: `[0x03, json_utf8({"desktop_id": "...", "action": "activate|new_window|focus|close"})]`
- `0x04` `DOCK_PIN_SET`: `[0x04, json_utf8({"desktop_id": "...", "pinned": bool})]`
- `0x05` `DOCK_SYSTEM_ACTION`: `[0x05, json_utf8({"action": "workspace_switch|media_play_pause|media_next|media_prev|media_seek_fwd|media_seek_back|volume_up|volume_down|volume_mute|mic_mute|lock|screenshot", "value": "..."})]`

### Linux -> Android Responses / Events
- `0x81` `DOCK_SNAPSHOT`: `[0x81, json_utf8(DockSnapshotPayload)]`
- `0x82` `DOCK_ICON_RESP`: `[0x82, id_len: u16 BE, id_utf8, hash_len: u16 BE, hash_utf8, png_bytes]`
- `0x83` `DOCK_LAUNCH_ACK`: `[0x83, json_utf8({"desktop_id": "...", "ok": bool, "action": "...", "error": "..."})]`
- `0x84` `DOCK_RUNTIME_UPDATE`: `[0x84, json_utf8(DockRuntimeUpdate)]`
- `0x85` `DOCK_MEDIA_SPECTRUM`: `[0x85, bar0: u8, bar1: u8, ..., bar15: u8]` (17 bytes total; 16 bars normalized `0..=100`)

## 6. Continuity Channel (`0x08`) Messages

All messages on `CHANNEL_CONTINUITY` (`0x08`) use standard `START` (`0x0001`) / continuation (`0x0000`) / `END` (`0x0002`) / `ABORT` (`0x0004`) multi-frame stream reassembly keyed on the composite `(channel_id, stream_id)` tuple with monotonic `SEQUENCE_NUMBER` starting at `0` on `START` (single-frame messages set `START | END` with `SEQUENCE_NUMBER = 0`).

- Stream IDs: Continuity assigns `STREAM_ID` in `0x4001..=0x7FFE`.
- Reassembled payload limit: **`256 KiB` (`262144` bytes)** maximum per message; streams exceeding `256 KiB` MUST be aborted/rejected before allocation.
- Payload layout (raw concatenated stream chunks, without `StreamStartMeta`):
  ```text
  [CONTINUITY_OP: u8, utf8_json_bytes...]
  ```
  Byte `0` is `CONTINUITY_OP` (`u8`), and bytes `1..` are a UTF-8 JSON object matching the opcode schema below.

### Android -> Linux (`0x01`..=`0x06`)

- `0x01` `CONT_NOTIF_POSTED`: `[0x01, json_utf8(MirroredNotification)]`
  Posted or updated Android `StatusBarNotification`:
  ```json
  {
    "key": "0|com.whatsapp|1042|null|10012",
    "package": "com.whatsapp",
    "app_name": "WhatsApp",
    "title": "Alice",
    "text": "Hey, are we still on for 7?",
    "sub_text": null,
    "timestamp_ms": 1732383215000,
    "clearable": true,
    "can_reply": true,
    "reply_label": "Reply",
    "actions": [
      {
        "id": "0",
        "label": "Mark as read"
      }
    ]
  }
  ```
  - `key` (`string`, required): Unique Android `StatusBarNotification.key`.
  - `package` (`string`, required): Originating Android package name.
  - `app_name` (`string`, required): Human-readable application name.
  - `title` (`string`, required): Notification title / summary (`""` if absent).
  - `text` (`string`, required): Notification body (`""` if absent).
  - `sub_text` (`string | null`, optional, default `null`): Secondary line / subtext.
  - `timestamp_ms` (`u64`, required): Notification timestamp in Unix epoch milliseconds.
  - `clearable` (`bool`, required): Whether the user can dismiss the notification.
  - `can_reply` (`bool`, required): Whether an inline `RemoteInput` reply target is available.
  - `reply_label` (`string | null`, optional, default `null`): Label for the inline reply action if present.
  - `actions` (`Array<{ "id": string, "label": string }>`, optional, default `[]`): Up to 3 non-reply interactive notification actions.

- `0x02` `CONT_NOTIF_REMOVED`: `[0x02, json_utf8(NotifRemoved)]`
  Notification dismissed or cancelled on Android:
  ```json
  {
    "key": "0|com.whatsapp|1042|null|10012"
  }
  ```

- `0x03` `CONT_NOTIF_SNAPSHOT`: `[0x03, json_utf8(NotifSnapshot)]`
  Full list of currently active Android notifications (sent on connect or in reply to `CONT_NOTIF_SYNC_REQ`):
  ```json
  {
    "notifications": [
      {
        "key": "0|com.whatsapp|1042|null|10012",
        "package": "com.whatsapp",
        "app_name": "WhatsApp",
        "title": "Alice",
        "text": "Hey, are we still on for 7?",
        "sub_text": null,
        "timestamp_ms": 1732383215000,
        "clearable": true,
        "can_reply": true,
        "reply_label": "Reply",
        "actions": []
      }
    ]
  }
  ```

- `0x04` `CONT_HANDOFF_FROM_PHONE`: `[0x04, json_utf8(HandoffUrl)]`
  URL handed off from Android to Linux:
  ```json
  {
    "url": "https://example.com/article",
    "title": "Example Article"
  }
  ```
  - `url` (`string`, required): Sanitized URL (`http://`, `https://`, or `mailto:` validated by Linux before launching `xdg-open`).
  - `title` (`string | null`, optional, default `null`): Optional title or label.

- `0x05` `CONT_PHONE_MEDIA_STATE`: `[0x05, json_utf8(PhoneMediaState)]`
  Current active phone `MediaSession` metadata, playback state, and music stream volume:
  ```json
  {
    "playing": true,
    "title": "Track Title",
    "artist": "Artist Name",
    "album": "Album Name",
    "app": "Spotify",
    "volume_pct": 75,
    "muted": false
  }
  ```
  - `playing` (`bool`, required): `true` while active playback is playing or buffering.
  - `title` (`string`, required): Track title (`""` when inactive/unknown).
  - `artist` (`string`, required): Track artist (`""` when inactive/unknown).
  - `album` (`string`, required): Album title (`""` when inactive/unknown).
  - `app` (`string`, required): Human-readable player name (`""` when inactive/unknown).
  - `volume_pct` (`u8`, required): Phone `STREAM_MUSIC` volume in `0..=100`.
  - `muted` (`bool`, required): Whether `STREAM_MUSIC` is muted.

- `0x06` `CONT_FIND_PHONE_STATE`: `[0x06, json_utf8(FindPhoneState)]`
  Current Find My Phone alarm/ring state on Android:
  ```json
  {
    "active": true
  }
  ```

### Linux -> Android (`0x81`..=`0x87`)

- `0x81` `CONT_NOTIF_DISMISS`: `[0x81, json_utf8({"key": "..."})]`
- `0x82` `CONT_NOTIF_REPLY`: `[0x82, json_utf8({"key": "...", "text": "..."})]`
- `0x83` `CONT_NOTIF_ACTION`: `[0x83, json_utf8({"key": "...", "action_id": "..."})]`
- `0x84` `CONT_HANDOFF_TO_PHONE`: `[0x84, json_utf8({"url": "https://...", "title": null})]` (`http`, `https`, `mailto`, `tel`, `geo` allowlist)
- `0x85` `CONT_FIND_PHONE`: `[0x85, json_utf8({"active": true, "duration_secs": 15})]` (`duration_secs` clamped to `3..=60`s)
- `0x86` `CONT_PHONE_MEDIA_CONTROL`: `[0x86, json_utf8({"action": "play_pause|next|prev|volume_up|volume_down|mute"})]`
- `0x87` `CONT_NOTIF_SYNC_REQ`: `[0x87, json_utf8({})]` (Requests an immediate `CONT_NOTIF_SNAPSHOT`, `CONT_PHONE_MEDIA_STATE`, and `CONT_FIND_PHONE_STATE` sync)

## 7. File Drop Channel (`0x09`)

Desktop -> Android drag-and-drop file transfer using `START` (`0x0001`) / continuation (`0x0000`) / `END` (`0x0002`) / `ABORT` (`0x0004`) multi-frame stream reassembly keyed by `(0x09, stream_id)` with monotonic `SEQUENCE_NUMBER` starting at `0` on `START` (single-frame transfers set `START | END` with `SEQUENCE_NUMBER = 0`).

- **Stream IDs**: `0x1001..=0x3FFE`.
- **Flow Control**: Governed by `FlowController` (`64` initial credits, `CREDIT_GRANT` on `CHANNEL_CTRL = 0x00` with `target_channel = 0x09`, `512 KB` / 32-chunk threshold).
- **Maximum File Size**: **`512 MiB` (`536870912` bytes)** hard cap; transfers exceeding `512 MiB` or mismatching declared `size` MUST be aborted via `FLAG_ABORT`.
- **`FLAG_START` Payload Layout (`FileDropStartMeta`)**:
  ```text
  [meta_len: u16 BE, meta_json_utf8 (meta_len bytes), initial_data...]
  ```
  - `meta_len`: `2..=4096` bytes; total `FLAG_START` frame payload MUST NOT exceed `16384` bytes (`MAX_PAYLOAD_SIZE`).
  - `meta_json_utf8`: UTF-8 JSON object:
    ```json
    {
      "name": "document.pdf",
      "mime": "application/pdf",
      "size": 1048576
    }
    ```
    - `name` (`string`, required, non-empty): Base filename.
    - `mime` (`string`, optional, defaults to `"application/octet-stream"` if omitted, null, or empty): File MIME type.
    - `size` (`u64`, required): Total file payload size in bytes.
    - Parsers MUST accept RFC 8259 escaped forward slashes (`\/`, e.g., `"application\/pdf"` from Android `org.json.JSONObject`), arbitrary key order, optional whitespace, `\uXXXX` escapes, and unknown extra fields.
- **Continuation / `FLAG_END` Payloads**: Raw file byte chunks (`<= 16384` bytes per frame).

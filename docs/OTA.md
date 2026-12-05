# OTA firmware updates: design and contract (v1)

Status: **draft for review** (2026-12-05). Owner: firmware (warren-well).
Reviewers: farm_management (server), Barnacle (iOS).

Two delivery paths, one mechanism:

1. **Wi-Fi from the server.** farm_management hosts signed releases; the
   device learns about a newer one in the reply to its normal check-in
   (`POST /tank_readings`) and downloads it.
2. **BLE from the phone.** Barnacle downloads the same signed file from the
   server and streams it to the device over a new GATT service.

Both write to the same inactive A/B slot, check the same signature and hash,
and use the same rollback and mark-valid rules.

## 1. Partition layout

`partitions.csv` (new, 16 MB flash). `nvs` keeps its current offset and size, so
stored Wi-Fi credentials, token and calibration survive the switch.

```
# Name,   Type, SubType, Offset,   Size
nvs,      data, nvs,     0x9000,   0x6000
phy_init, data, phy,     0xf000,   0x1000
otadata,  data, ota,     0x10000,  0x2000
ota_0,    app,  ota_0,   0x20000,  0x400000
ota_1,    app,  ota_1,   0x420000, 0x400000
```

Current image is 1.33 MB, so a 4 MB slot leaves room to grow; 7.8 MB stays free.
No `factory` partition: the USB-flashed image lives in `ota_0`.

Bootloader: the ESP-IDF v6.1 2nd-stage bootloader that espflash 4.6 ships.
It is built **without** `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`, so it does not
time out a pending image by itself. It does skip an otadata entry whose state
is `INVALID` or `ABORTED` and falls back to the other entry. Rollback is
therefore driven by the application (§5), and works the same if a rollback-
enabled bootloader is installed later.

## 2. Release file (`.wwota`)

One file, used unchanged by the server, the phone and the device:

```
[ 256-byte signed header ][ ESP-IDF app image, as written by `espflash save-image` ]
```

Header, little-endian, fixed offsets:

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 8 | magic | `"WWOTA\0\0\x01"` (bytes `57 57 4f 54 41 00 00 01`) |
| 8 | 2 | header_len | 256 |
| 10 | 2 | format | 1 |
| 12 | 4 | flags | 0 (reserved) |
| 16 | 16 | product | `"warren-well-tank"` (exactly 16 bytes, no NUL) |
| 32 | 8 | chip | `"esp32c6"` NUL-padded |
| 40 | 32 | version | semver string, NUL-padded, e.g. `"0.2.0"` (same as the app descriptor) |
| 72 | 4 | version_code | u32, `major*1_000_000 + minor*1_000 + patch` (0.2.0 → 2000) |
| 76 | 4 | image_size | u32, bytes of app image after the header |
| 80 | 32 | image_sha256 | SHA-256 of the app image bytes |
| 112 | 8 | build_unix | u64 seconds |
| 120 | 8 | key_id | first 8 bytes of SHA-256(public key) |
| 128 | 64 | reserved | zero |
| 192 | 64 | signature | Ed25519 (RFC 8032, pure) over bytes 0..192 |

The file's total size is `256 + image_size`. A **file SHA-256** (over the whole
`.wwota`) is used for transport checks and BLE resume only; security comes from
the signature.

### Signing

* Ed25519. The device holds a small list of trusted public keys baked into the
  firmware (`keys/ota-release-ed25519.pub`, committed). `key_id` selects one.
  Rotation: ship a firmware that trusts old+new, then sign with the new key.
* The private key lives on Alexey's Mac only, at
  `~/.config/warren-well/ota-signing-key` (mode 0600, override with
  `WW_OTA_KEY_FILE`). Never in git, on the bus, or in logs. Back it up in a
  password manager; losing it means a USB flash to install a new public key.
* Host tool `tools/ota-tool` (Rust, std): `keygen`, `sign <app.bin> -o <file.wwota>`
  (reads version from the image's app descriptor), `inspect <file.wwota>`,
  `verify <file.wwota>`.
* Server and phone **may** verify the signature (Ruby: `OpenSSL::PKey` Ed25519
  with the PEM in `keys/`), but the device is the only enforcement point.

### Device acceptance checks (both paths, before anything is written)

1. magic, header_len, format match; product == `warren-well-tank`, chip == `esp32c6`.
2. `key_id` is trusted and the signature verifies.
3. `version_code > running version_code` (no downgrade, no reinstall). To go
   back, publish the old code with a higher version.
4. `image_size <= slot size` (4 MB).
5. Running image is **valid** (not pending verification), otherwise the fallback
   slot would be overwritten.
6. Power OK: hook `ota::power_ok()`; returns true today, will check battery
   voltage later (refuse with `low_battery`).
7. No other OTA session is running (Wi-Fi and BLE share one lock).

Then the image is streamed into the inactive slot (4 KB sector erase + write),
hashed on the fly, compared to `image_sha256`, re-read from flash and hashed
again, and only then is otadata switched (§5).

## 3. Version and OTA state reporting (device → server)

Added to `POST /tank_readings` and `POST /devices/enroll` bodies (existing
`fw` stays):

```json
"fw": "0.2.0",
"fw_code": 2000,
"ota": {"slot": 1, "img": "valid", "last": "ok", "last_code": 2000, "err": null}
```

| Field | Values |
|---|---|
| `fw_code` | version_code of the running image |
| `ota.slot` | 0 or 1, running slot |
| `ota.img` | `valid` (confirmed), `pending` (new image on trial, §5) |
| `ota.last` | outcome of the most recent update attempt: `none`, `ok` (installed and confirmed), `failed` (download/verify/flash error, nothing changed), `rolled_back` |
| `ota.last_code` | version_code that attempt was for, or null |
| `ota.err` | short reason for `failed` / `rolled_back`: the error names in §6, plus `boot_failed` (crashed/reset 3× before confirming) and `no_confirm` (not confirmed in 10 min) |

Older firmware (0.1.x) sends none of this; the server treats missing `fw_code`
as "unknown, older than any release".

## 4. Wi-Fi path (server → device)

### Reply block

In the 200/201 reply to `POST /tank_readings` (the slot reserved in
PROTOCOL.md), present only when the server wants this device to update:

```json
"firmware": {
  "version": "0.3.0",
  "version_code": 3000,
  "size": 1400256,
  "sha256": "<hex sha256 of the whole .wwota>",
  "path": "/firmware/releases/12/download",
  "force": false
}
```

* `path` is appended to the device's API base, exactly like `/tank_readings`.
* Server rule: send the block when the latest **published** release for product
  `warren-well-tank` has `version_code > device.fw_code` and updates are enabled
  for the device. `force: true` only when an admin clicked "retry" for a
  version this device rolled back or failed.
* Device rule: install if `version_code > fw_code` and either it is not the
  device's `blocked_code` (the last version that rolled back or failed) or
  `force` is true. Otherwise ignore the block.
* Reply stays ≤ 1 KB.

### Download

```
GET <base><path>
Authorization: Bearer <api_token>
Connection: close
```

* 200, `Content-Type: application/octet-stream`, `Content-Length` = file size,
  body = the `.wwota` file. No chunked encoding, no gzip. Range support not
  required (an interrupted download restarts from 0 at the next check-in).
* 401/403/404 as elsewhere; the device records `failed` with `http_<code>`.
* The device checks the header as soon as 256 bytes arrive and aborts the
  download if it is unacceptable.
* After success the device reboots into the new image; its first check-in
  reports `fw_code` = new, `ota.img = pending`, then `valid` once confirmed.
  A failure is reported in the next normal report.

Optional, not in v1: push from the device's local web UI.

## 5. Rollback and mark-valid rules

OTA record in flash (`nvs` map key 2): `pending_code`, `pending_slot`,
`boot_attempts`, `source` (wifi/ble), `last`, `last_code`, `err`,
`blocked_code`.

**Activating** (after a verified download): write the record
(`pending_*`, `boot_attempts = 0`), set otadata to the new slot with state
`NEW`, reboot.

**Every boot**, first thing after `esp_hal::init`:

1. otadata empty (first boot after USB flash) → write an entry selecting the
   booted slot, state `VALID`. (Also avoids a sequence-number bug in
   esp-bootloader-esp-idf 0.6 when switching from "factory" to `ota_1`.)
2. Booted slot ≠ `pending_slot` while a pending record exists → the bootloader
   fell back: record `last = rolled_back`, `blocked_code = pending_code`, clear
   pending.
3. Booted image state `NEW`/`PENDING_VERIFY` → on trial:
   `boot_attempts += 1` (persisted). If it exceeds **3** → mark the entry
   `INVALID` and reset; the bootloader boots the previous slot, which then
   records `rolled_back` / `boot_failed`. Otherwise set `PENDING_VERIFY`, start
   a hardware watchdog (a hang resets and counts as an attempt) and keep the BLE
   window open for the whole trial.

**Confirm (mark `VALID`)** when all of:

* uptime ≥ 60 s and the level task has produced at least one snapshot
  (a sensor fault still counts; the task is alive), and
* **either** the farm server answered an HTTP request from this image (any status:
  2xx, 401, 403, 429 — it proves Wi-Fi + TCP + HTTP work), **or** a phone sent
  the BLE `CONFIRM` command.

The principle: an image is kept only if it has shown a working update path
(Wi-Fi to the server, or BLE to a phone), so a mistake can always be fixed
without USB.

**Roll back** if not confirmed within **10 minutes** of uptime (`no_confirm`), or
after 3 boots without confirming (`boot_failed`). Rollback = mark `INVALID`,
reset.

No-Wi-Fi cases:

* BLE update on a board with no Wi-Fi configured or Wi-Fi down: the phone that
  did the update reconnects after the reboot and sends `CONFIRM`. Wi-Fi being
  down does not cause a rollback as long as the phone confirms.
* Wi-Fi update, then Wi-Fi drops within 10 minutes and no phone around: the image
  rolls back. This is the safe outcome; the version is blocked and an admin can
  retry it (`force`), or a phone can install it over BLE.
* A bad image whose Wi-Fi is broken but whose BLE works can be kept by a phone
  confirm; it can still be replaced over BLE.

While an image is pending, new OTA sessions are refused (`pending_verify`).

## 6. BLE OTA protocol

New GATT service next to the existing tank service, same UUID base:

| UUID | Name | Properties | Content |
|---|---|---|---|
| `7a1e0010-5a7e-4a6b-9b0e-2b4c6d8e0f10` | OTA service | | |
| `7a1e0011-…` | control | write, notify | commands and responses (binary, below) |
| `7a1e0012-…` | data | write without response | `[u32 offset LE][payload]`, payload ≤ 240 bytes |
| `7a1e0013-…` | info | read, notify | JSON ≤ 200 bytes (below) |

(`…` = `-5a7e-4a6b-9b0e-2b4c6d8e0f10`.) The phone subscribes to control and info
notifications before writing anything.

### Info JSON

```json
{"id":"f0f5bd0bece4","fw":"0.2.0","code":2000,"img":"valid",
 "ota":"idle","off":0,"len":0,"last":"none","lc":null,"err":null}
```

Hard cap **180 bytes** (fits a notification at ATT MTU 185); version strings are
limited to `x.y.z` with each part < 1000. `lc` = last_code. `ota` = session state: `idle`, `rx` (receiving), `verify`, `done` (rebooting into
the new image), `error`. `off`/`len` = progress in bytes. `id` is the device id
the server knows (`device_id`). Notified on every state change and about every
16 KB of progress.

### Commands (phone → control)

| Bytes | Command |
|---|---|
| `01` `u32 file_len` `32B file_sha256` | BEGIN |
| `02` | FINISH |
| `03` | ABORT |
| `04` | CONFIRM (mark the running pending image valid) |

### Responses (device → control notify)

| Bytes | Meaning |
|---|---|
| `81` `status` `u32 next_offset` `u16 window` | BEGIN result. `next_offset` > 0 means resume. `window` = max unacknowledged bytes in flight. |
| `82` `u32 acked_offset` | ACK: everything below `acked_offset` is in flash. Sent at least every `window/2` bytes and at end of file. |
| `83` `status` `u32 expected_offset` | error. `bad_offset` (7) is recoverable: resend from `expected_offset`. Any other status ends the session. |
| `84` `status` | FINISH result. 0 = verified and activated; the device reboots ~1 s later. |
| `85` `status` | ABORT result |
| `86` `status` | CONFIRM result (`not_pending` if the image was already valid) |

### Flow

1. Read info; ask the server whether a newer release exists for `id`.
2. Download the `.wwota` from the server; check its file SHA-256.
3. BEGIN → `81 00 next_offset window`.
4. Send data from `next_offset`, never more than `window` bytes past the last
   ACK. The device checks the header after the first 256 bytes and answers
   `83 <status>` if it is unacceptable (bad signature, not newer, …).
5. On `83 07 expected` rewind to `expected` (a dropped packet).
6. After the last ACK (== file_len) send FINISH. Device checks the file
   SHA-256, image SHA-256, re-reads flash, activates, sends `84 00`, reboots.
7. Reconnect (the device advertises again within seconds and stays
   discoverable during the trial), read info: `code` == new and `img` ==
   `pending` → write CONFIRM → `86 00` → `img: valid`. If `code` is the old one
   and `last` == `rolled_back`, show "update failed".

Disconnects: the session (offset, hash state) is kept in RAM for 10 minutes; a
BEGIN with the same `file_len` + `file_sha256` resumes at `next_offset`. A reboot
or a different file starts over. Nothing touches otadata until FINISH succeeds,
so an interrupted transfer always leaves the board on its working image.

### Status codes (shared with `ota.err` in reports)

| Code | Name | |
|---|---|---|
| 0 | `ok` | |
| 1 | `busy` | another OTA session (Wi-Fi or BLE) is running |
| 2 | `bad_header` | magic/format/length wrong |
| 3 | `bad_signature` | unknown key or signature does not verify |
| 4 | `wrong_product` | product or chip mismatch |
| 5 | `not_newer` | version_code ≤ running |
| 6 | `too_large` | image does not fit the slot, or file_len ≠ 256 + image_size |
| 7 | `bad_offset` | recoverable, resend from expected offset |
| 8 | `flash_error` | |
| 9 | `hash_mismatch` | file or image SHA-256 wrong, or flash read-back differs |
| 10 | `no_session` | FINISH/data without BEGIN |
| 11 | `pending_verify` | running image not yet confirmed |
| 12 | `low_battery` | reserved, power hook refused |
| 13 | `not_pending` | CONFIRM when the image is already valid |

### Authorization over BLE

No pairing or device secret for OTA in v1. Reasons:

* The signature is the real gate: a nearby phone can only install a release
  signed by Alexey's key, and only one **newer** than what runs (no downgrade to
  an old buggy release).
* The device only advertises for 5 minutes after boot or a BOOT-button press
  (and while unprovisioned or on trial), so connecting needs physical presence
  near the tank at the right time.
* The existing tank service is already open: any phone in range during the
  window can change Wi-Fi, the server URL or factory-reset the board. Locking
  OTA alone would not change the board's exposure. BLE authorization
  (LE Secure Connections pairing with a passkey, or a per-device secret issued
  by the server) should be done for the **whole** GATT table as a separate
  piece of work.

Worst case for a hostile phone: it installs the latest genuine release early,
or starts and aborts transfers (flash wear in the inactive slot only).

## 7. What each side builds

**Firmware (warren-well, this repo):** partitions + espflash config,
`tank-core::ota` (header parse/verify, version codes, state machine, host tests),
`src/app/ota.rs` (slot writer, boot check, confirm/rollback, watchdog), reporter
changes (`fw_code`, `ota` block, `firmware` reply, download), BLE OTA service,
`tools/ota-tool`, docs (release, one-time USB flash).

**Server (farm_management):** `FirmwareRelease` (product, version, version_code,
size, image_sha256, file_sha256, notes, published_at, file attachment). Upload
in the admin UI (and/or a rake task) parses the header, rejects bad product or
duplicate version_code, ideally verifies the signature. Store `fw_code` and the
`ota` block per device and show them. Send the `firmware` reply block per §4;
serve the download for the device token. A per-device "updates enabled"
switch and a "retry" (force) action. Mobile API for Barnacle: latest release
for a device id + authenticated download of the same file, plus the device's
last-reported `fw`/`ota` state.

**Barnacle:** show firmware version and update state (from BLE info and/or the
server), "Update available" → download → BLE transfer with progress →
reconnect → CONFIRM → done / failed. Keep the UI modest.

## 8. Open points for review

* Server: route names for the mobile endpoints are yours; tell us what you pick.
* Server: is any HTTP status a good enough "server reached" proof for the
  confirm rule, or do you want 2xx only? (Firmware proposes any status, so a
  pending-approval device does not roll back.)
* iOS: 240-byte payloads assume ATT MTU ≥ 247; with a smaller MTU use
  `maximumWriteValueLength(for: .withoutResponse) - 4`.

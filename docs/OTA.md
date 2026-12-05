# OTA firmware updates: design and contract (v1)

Status: **agreed** (2026-12-05) between firmware (warren-well, owner),
farm_management (server, PR alexx-avdeev/farm_management#110) and Barnacle (iOS);
implemented on `feature/ota`. Not yet exercised on the real board.

Quick links: [release steps](#9-releasing-a-new-version) ·
[one-time USB flash](#10-one-time-usb-flash-to-the-ota-layout) ·
[risks](#11-risks-and-things-to-check-on-the-bench).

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

The OTA-capable image is about 1.5 MB, so a 4 MB slot leaves room to grow; 7.8 MB stays free.
No `factory` partition: the USB-flashed image lives in `ota_0`.

Bootloader: the ESP-IDF v6.1 2nd-stage bootloader that espflash 4.6 ships.
It is built **without** `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`, so it does not
time out a pending image by itself. It does skip an otadata entry whose state
is `INVALID` or `ABORTED` and falls back to the other entry. Rollback is
therefore driven by the application (§5), and works the same if a rollback-
enabled bootloader is installed later.

Source, ESP-IDF `release/v6.1` (what espflash 4.6's
`resources/bootloaders/manifest.yaml` builds, with no rollback option):

* `components/bootloader_support/src/bootloader_common_loader.c`:
  `bootloader_common_ota_select_invalid()` is
  `ota_seq == 0xFFFFFFFF || state == INVALID || state == ABORTED`, and
  `bootloader_common_get_active_otadata()` only picks entries that are not
  invalid and have a good CRC. Independent of the rollback option.
* `components/bootloader_support/src/bootloader_utility.c`: the
  `NEW → PENDING_VERIFY` rewrite is inside `#ifdef CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`,
  so here `NEW`/`PENDING_VERIFY` boot like valid entries and only the app
  changes them. With empty otadata and no factory partition the bootloader
  boots `ota_0`.
* If the selected image fails to load, the bootloader tries the other app
  partitions.

The firmware reads and writes the partition table and otadata itself
(`crates/tank-core/src/partition.rs`, host-tested against the table espflash
4.6.0 generates from `partitions.csv` and the entry the bootloader writes),
through the single `FlashStorage` in `src/app/flash.rs`. It does not use
`esp-bootloader-esp-idf`'s partition reader or `Ota` API: 0.2.0 did, and on
the board the reader failed (OTA stayed disabled, §11); the crate's `Ota` also
computes sequence 0 when switching from empty otadata straight to `ota_1`, and
lets a new entry inherit the old sector's state. A new selection is always
written to the sector that does *not* hold the currently selected entry, with
`seq` chosen so that `(seq - 1) % 2` is the target slot, and an explicit
state. The crate's reader still runs once per boot as a logged diagnostic.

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
| 40 | 32 | version | `x.y.z`, each part < 1000, NUL-padded, e.g. `"0.2.0"` (same as the app descriptor and Cargo.toml) |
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
* Real key: `key_id` **`55e1dc5d4fb44ddd`**, public key
  `0da37818130a4fed95675b49cb3db0264e1fc54b5182ac568635e32e43914246`
  (`keys/ota-release-ed25519.pub.hex`, PEM next to it; the server has a copy).
* Host tool `tools/ota-tool.sh` (wraps the Rust crate in `tools/ota-tool`):
  `keygen` (once; refuses to overwrite), `pubkey`, `sign <app.bin> -o <file.wwota>`
  (reads the version from the image's app descriptor, refuses a key that is not
  in `keys/`), `inspect <file.wwota>` (prints fields, both SHA-256s, checks the
  signature against `keys/`).
* Host tests use a throwaway key; the real seed is never printed by the tool.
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
"ota": {"slot": 1, "img": "valid", "last": "ok", "last_code": 2000, "err": null, "n": 3}
```

Also in `GET /api/status` on the device. Report bodies are now up to 640 bytes
(was 512).

| Field | Values |
|---|---|
| `fw_code` | version_code of the running image |
| `ota.slot` | 0 or 1, running slot |
| `ota.img` | `valid` (confirmed), `pending` (new image on trial, §5) |
| `ota.last` | outcome of the most recent update attempt: `none`, `ok` (installed and confirmed), `failed` (download/verify/flash error, nothing changed), `rolled_back` |
| `ota.last_code` | version_code that attempt was for, or null |
| `ota.err` | short reason for `failed` / `rolled_back`: the error names in §6, plus `boot_failed` (crashed/reset 3× before confirming, or would not load), `no_confirm` (not confirmed in 10 min), `http_<code>`, `connect`, `timeout`, `interrupted` |
| `ota.n` | install attempts started, ever (+1 when a Wi-Fi download starts or a BLE BEGIN opens a new session; not on resume). The server uses it to end a `force` retry. |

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
  device's `blocked_code` or `force` is true; a version that failed
  transiently in this boot is retried at most once an hour. Otherwise ignore
  the block.
* `blocked_code` is set only by **permanent** outcomes: `rolled_back`
  (`boot_failed`, `no_confirm`) and `failed` with `bad_header`,
  `bad_signature`, `wrong_product`, `too_large`, `hash_mismatch`. Transient
  failures (`connect`, `timeout`, `http_<code>`, `interrupted`, `flash_error`,
  `busy`, …) are reported but not blocked. The server suppresses the block on
  the same rule.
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
   booted slot, state `VALID`. (In practice the bootloader has already
   written `seq 1` with no state on the first boot after a USB flash, so this
   is the `MarkValid` case below.)
2. Booted slot ≠ `pending_slot` while a pending record exists → the bootloader
   fell back: record `last = rolled_back`, `blocked_code = pending_code`, clear
   pending.
3. Booted image state `NEW`/`PENDING_VERIFY` → on trial:
   `boot_attempts += 1` (persisted). If it exceeds **3** → mark the entry
   `INVALID` and reset; the bootloader boots the previous slot, which then
   records `rolled_back` / `boot_failed`. Otherwise set `PENDING_VERIFY`, start
   a hardware watchdog (a hang resets and counts as an attempt) and keep the BLE
   window open for the whole trial.

The boot check runs right after the heap is set up, before any radio,
sensor or task, and persists `boot_attempts` first. Panics end in a
**reset** (esp-backtrace `custom-halt` → `software_reset`; its default would
halt forever), so a crashing image burns its attempts. On a trial boot
the RTC watchdog (30 s, system reset) is armed right after the boot check,
before radios, BLE and the sensor start, so a hang during init resets too.
From then on the supervisor task feeds it every 5 s, unconditionally and from
that task only: if the executor wedges, the task stops and the board resets
(a failed boot attempt). Feeding is deliberately not tied to the level task's
sample counter (the sample interval is configurable); a level task that never
samples fails the health check and is rolled back at the deadline instead. A panic *before* the boot check (inside
`esp_hal::init`) would still loop; that code is the same in every release.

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

Timing: the reporter's first check-in is 5 s after boot, it checks in as soon
as Wi-Fi gets an IP during a trial, and its retry backoff is capped at 60 s
during a trial (5 min otherwise), so a trial image gets roughly ten tries to
reach the server inside the 10-minute window.

A phone's CONFIRM is **latched**: it is answered `86 00` at once (also before
uptime 60 s) and the image becomes valid as soon as the alive check passes.
A stranger's CONFIRM therefore cannot keep an image that fails the alive check.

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
| `7a1e0012-…` | data | write without response | `[u32 offset LE][payload]`, payload 1..240 bytes, any length (last one short) |
| `7a1e0013-…` | info | read, notify | JSON ≤ 200 bytes (below) |

(`…` = `-5a7e-4a6b-9b0e-2b4c6d8e0f10`.) The phone subscribes to control and info
notifications before writing anything. The service is appended after the tank
service, so the tank service's handles are unchanged. trouble-host 0.7 has no
Service Changed characteristic, so a phone that cached the 0.1.x table may not
see `7a1e0010` until Bluetooth is toggled or the device is forgotten (once,
after the USB flash).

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
| `82` `u32 acked_offset` | ACK: everything below `acked_offset` is accepted into the session (and survives a disconnect). Sent every 1 KB and at end of file. `window` is 2048 today. |
| `83` `status` `u32 expected_offset` | error. `bad_offset` (7) is recoverable: resend from `expected_offset`. Any other status ends the session. |
| `84` `status` | FINISH result. 0 = verified and activated; the device reboots ~1 s later. |
| `85` `status` | ABORT result |
| `86` `status` | CONFIRM result: `ok` (latched, §5), `not_pending` (13) if the image is already valid |

Data writes with an offset below the expected one are ignored (duplicates);
above it the device answers `83 07 expected`.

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
  piece of work. All OTA writes already pass through one hook,
  `ble::authorized()`, for that.

Worst case for a hostile phone: it installs the latest genuine release early,
starts and aborts transfers (flash wear in the inactive slot only; ABORT only
drops a BLE session, never a Wi-Fi download or otadata), or sends CONFIRM,
which cannot keep an image that fails the alive check.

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

## 8. Decisions from review

* Any HTTP status from the server counts as "reached" (server agreed).
* Mobile API (server's choice, see farm_management `docs/mobile_api.md`):
  `device.firmware` block, `GET /firmware_releases/latest?device_id=&fw_code=`,
  `GET /firmware_releases/:id/download`, `POST /devices/:id/firmware_retry`.
  Device download route: `GET <base>/firmware/<id>/download` (the `path` is opaque).
* Payload length: `min(240, maximumWriteValueLength(.withoutResponse) - 4)`.
* `ota.n` added for the server's force/retry logic.

## 9. Releasing a new version

On the Mac, in the warren-well checkout:

1. Bump `version` in the root `Cargo.toml` (`x.y.z`, each part < 1000; the
   version_code must go up). Commit.
2. Build for the real hardware and convert to an app image:
   ```sh
   cargo build --release --no-default-features
   mkdir -p dist
   espflash save-image --chip esp32c6 \
     target/riscv32imac-unknown-none-elf/release/water_meter dist/water_meter-X.Y.Z.bin
   ```
3. Sign (reads `~/.config/warren-well/ota-signing-key`):
   ```sh
   tools/ota-tool.sh sign dist/water_meter-X.Y.Z.bin -o dist/warren-well-tank-X.Y.Z.wwota
   tools/ota-tool.sh inspect dist/warren-well-tank-X.Y.Z.wwota   # must say "signature ok"
   ```
4. Upload the `.wwota` in farm_management (Firmware page, or
   `bin/rails firmware:upload FILE=… PUBLISH=1`), then publish it.
5. **Wi-Fi path:** every enabled board picks it up at its next check-in
   (≤ report interval, 5 min by default), downloads it (~10-30 s), reboots,
   reports `img: pending`, then `valid` within a minute or two. On failure the
   board stays on (or returns to) the old version and reports
   `last: failed|rolled_back` with `err`; Retry on the device page sends
   `force`.
6. **BLE path:** in Barnacle open the device, "Update over Bluetooth"; it
   downloads the same file, streams it (~1-2 min), waits for the reboot,
   reconnects and confirms.

The signing key: `~/.config/warren-well/ota-signing-key` (32-byte seed as
hex, mode 0600, directory 0700). Never commit it, paste it, or put it on the
bus. **Back it up** now as a secure note in a password manager (open the file
locally and copy its one line; never into a chat, ticket or shared terminal
log). If it is lost, new releases cannot be signed for boards in the
field; recovering needs a USB flash of a firmware with a new public key.
To rotate: `WW_OTA_KEY_FILE=… tools/ota-tool.sh keygen --pub-dir keys/next`,
ship a release that trusts both keys (`TRUSTED_KEYS` in `src/app/ota.rs`),
then sign with the new one.

## 10. One-time USB flash to the OTA layout

The board currently runs 0.1.x with espflash's default table (one big
`factory` app at 0x10000). Once, over USB (board on `/dev/cu.usbmodem2101`,
espflash 4.6.0):

```sh
cd ~/Development/Projects/warren-well
git fetch origin && git checkout fix/ota-partition-read   # or main, once that PR is merged
cargo build --release --no-default-features
espflash flash --chip esp32c6 --port /dev/cu.usbmodem2101 \
  --partition-table partitions.csv --flash-size 16mb --erase-parts otadata \
  --monitor target/riscv32imac-unknown-none-elf/release/water_meter
```

(`espflash.toml` already names the partition table and flash size, so plain
`cargo run --release --no-default-features` does the same; the runner adds
`--erase-parts otadata`.)

What happens:

* espflash writes the bootloader (same one as before), the new partition table
  at 0x8000, and the app into `ota_0` at 0x20000, and erases otadata
  (0x10000-0x11fff, which held the start of the old app).
* The OTA record (nvs map key 2) did not exist before 0.2.0 (0.1.x only used
  key 1, the config; 0.2.0 found no usable partition table and never wrote
  it), so the first boot starts from an empty record:
  `last: none`, nothing blocked, no false `rolled_back`. A record that does
  not decode, or has another format version, is also treated as empty.
* **NVS is kept**: `nvs` stays at 0x9000, 24 KB, and espflash does not touch
  it, so Wi-Fi credentials, server URL, token and calibration survive. Do
  **not** pass `--erase-all` (that wipes them; the board would need BLE
  provisioning again and re-enrolment on the server).
* First boot logs, in this order:
  `flash: 16384 KB detected, encryption false`,
  `ota: diag: crate partition reader ok (5 entries)` (or `failed: …`; either
  way it is only a diagnostic),
  `ota: fw 0.2.1 (2001) in slot 0, otadata [Some(OtaEntry { seq: 1, state: Undefined }), None] -> MarkValid`,
  `ota: otadata[0] = seq 1 Valid (slot 0)`, then `config loaded from flash`.
  The board reports `fw_code: 2001`, `ota.img: valid`, and the BLE OTA info
  shows `"img":"valid"`. Any `ota: … OTA disabled` line means it did not work.
* iPhones that saw the board before may need Bluetooth toggled once to see the
  new OTA service (§6).

From then on, USB flashing for development (`cargo run`) still works: it writes
`ota_0` and erases otadata, so the board boots what was just flashed.

## 11. Risks and things to check on the bench

* **0.2.0 on the board: OTA disabled.** The one-time USB flash of 0.2.0
  (2026-12-05) installed the new table and the bootloader booted `ota_0`, but
  the app logged `partition table has no otadata/ota_0/ota_1; OTA disabled`.
  0.2.0 read the table through `esp-bootloader-esp-idf` 0.6 on a second
  `FlashStorage` built from `FLASH::steal()`, and swallowed the error. Reading
  the crate sources did not show a definite cause (the table bytes, MD5 and
  the crate's checks all agree; `FlashStorage::new` re-runs flash-size
  detection, the crate reads through the unaligned `read` path with a 4 KB
  stack buffer). 0.2.1 avoids all of it (one shared `FlashStorage`, own
  parser, aligned `read_nor`, exact errors logged) and keeps the crate
  reader as a diagnostic, so the next boot log shows which part failed.
* **Not exercised end to end on hardware yet.** First real check: flash 0.2.1
  over USB, then publish a 0.2.2 and watch the serial log through download, reboot,
  trial, confirm. Then a deliberately bad 0.2.3 (e.g. `panic!()` after boot)
  to see the three-boot rollback, and one that never reaches the server
  (wrong API path compiled in) for the 10-minute rollback.
* Bootloader behaviour is taken from ESP-IDF source (§1), not observed.
* Flash erases (4 KB, ~45 ms each, interrupts off; erase + write of a sector
  happen under one lock of the shared flash) run while Wi-Fi/BLE are
  active; a download or transfer may slow down but should not drop links.
  BLE window 2 KB keeps in-flight packets under trouble-host's 16-packet pool.
* BLE while Wi-Fi is down or unconfigured relies on the existing coexistence
  workaround (README quirks); not re-verified on the PWM branch.
* A confirmed image whose Wi-Fi is broken can only be replaced over BLE.
* Battery: `ota::power_ok()` always says yes until voltage telemetry exists.

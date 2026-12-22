# Rabbit water tank level monitor (ESP32-C6, bare-metal Rust)

Measures the water level in a square drinker tank with a **PWM trigger/echo
ultrasonic module** (GODIYMODULES PWM-DC5VULT-001; protocol partly unverified,
see [Sensor](#sensor-pwm-trigger--echo-module)), exposes it over **BLE** and a **local web UI**, and reports
to a Ruby on Rails farm-management app over plain HTTP on the LAN.

`no_std` / `no_main`: esp-hal + Embassy, no ESP-IDF C code. Design and
decisions: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md); server protocol:
[`docs/PROTOCOL.md`](docs/PROTOCOL.md).

## Layout

```
crates/tank-core/   hardware-independent logic (echo-pulse decoder, median filter,
                    tank maths, level state machine, config + report types);
                    unit-tested on the host
src/main.rs         firmware entry: init, task wiring
src/app/            hardware tasks: storage, wifi, ble, web (+ index.html),
                    level sampler (PWM module on GPIO or simulator), reporter, control
tools/              BLE test scripts, test-hotspot configs
docs/               architecture proposal
```

## Status

| Area | State |
|---|---|
| Level pipeline | echo decoder, filter, tank maths, state machine done; **simulated sensor** by default (`sim-sensor`). PWM-module driver builds with `--no-default-features` but is **not yet tested on hardware** |
| Config in flash | done (`nvs` partition, postcard via sequential-storage) |
| WiFi station | done; reconnects, scans while unprovisioned |
| BLE provisioning | done, tested end to end (see service table below); no pairing/PIN yet |
| Local web UI / JSON API | done, tested; no auth (LAN only) |
| Reporter | done: HTTP POST per [`docs/PROTOCOL.md`](docs/PROTOCOL.md), offline queue with byte-identical retries, server config + time applied from the reply; verified against the real Rails endpoint |
| Enrolment | done: zero-touch — device requests a token from the server, admin approves in the farm app; 403/401 handling, self re-enrol |
| mDNS | implemented: answers `tank-xxxx.local`, advertises the web UI as `_http._tcp`, finds the farm app via `_farmos._tcp` when no server URL is set (see below); verified on hardware against the farm app: configured URL, discovery, server outage and recovery |
| OTA | implemented, **not yet tested on hardware**: A/B slots (`partitions.csv`), Ed25519-signed `.wwota` releases, Wi-Fi download offered by the server on check-in, BLE transfer from Barnacle, app-driven rollback. Design, release steps and the one-time USB flash: [`docs/OTA.md`](docs/OTA.md) |

## Screenshots

Local web UI served by the device (simulated sensor), desktop and phone:

<p>
<img src="docs/screenshots/web-ui.png" alt="Web UI, light" width="640">
<img src="docs/screenshots/web-ui-phone.png" alt="Web UI on a phone" width="200">
</p>

Dark mode follows the browser setting:

<img src="docs/screenshots/web-ui-dark.png" alt="Web UI, dark" width="640">

## First-time WiFi setup from a phone

1. Install **nRF Connect for Mobile** (Android/iOS). The device advertises as
   `tank-xxxx` whenever it has no WiFi credentials.
2. Connect, open service `7a1e0001…`, write (UTF-8 text) the SSID to `…0002`,
   the password to `…0003`, optionally the server URL to `…0004`.
3. Write byte `01` to `…0009` (save + apply). Read `…0008` to see
   `"wifi":true`, the IP and `"srv":"pending"`.
4. The device enrols itself with the farm app; approve it there (it appears
   with this name and device id). Nothing else to type.
5. Open `http://<ip>/` on the same WiFi: the page above, with the WiFi fields
   in the form for later changes.

Known issue: while unprovisioned, BLE is only on air during the periodic WiFi
scans (see quirks below), so the phone may need a few scan attempts. A SoftAP
captive portal and mDNS are planned to make this smoother.

## Build, flash, monitor

Toolchain: rustup stable (≥1.95), target `riscv32imac-unknown-none-elf`,
`espflash`. Serial access needs the `dialout` group.

```sh
cargo build --release                      # simulated sensor
cargo build --release --no-default-features  # real PWM module: trigger GPIO5, echo GPIO4
cargo run --release                        # flash + monitor (espflash)
cargo test -p tank-core --target "$(rustc -vV | sed -n 's/^host: //p')" \
  --config 'unstable.build-std=["std","panic_abort"]'   # host unit tests
tools/ota-tool.sh inspect dist/x.wwota     # OTA release tool (sign / inspect)
```

Flashing uses `partitions.csv` (via `espflash.toml`) and erases `otadata`, so
the board boots the image just flashed into `ota_0`. Moving a board from the
old single-`factory` layout: see [docs/OTA.md §10](docs/OTA.md#10-one-time-usb-flash-to-the-ota-layout);
the stored config survives.

Build-time defaults for a freshly erased board (only used when flash holds no
config): `WIFI_SSID`, `WIFI_PASSWORD`, `API_URL` (API base, e.g. `http://10.10.1.16:4000/api/v1`; leave unset to discover the server via mDNS), `API_TOKEN` (optional; normally the device enrols itself) environment variables.

Log level: `ESP_LOG` in `.cargo/esp-config.toml` (default `info`). For a
non-interactive capture: `stty -F /dev/ttyACM0 115200 raw -echo; timeout 30 cat /dev/ttyACM0`.

## Features

| Feature | Default | Effect |
|---|---|---|
| `sim-sensor` | on | simulated draining tank; its echo pulse timings go through the real decoder. Off = drive the PWM module |
| `ble-only` | off | diagnostic: no WiFi/web at all |

## Sensor: PWM trigger / echo module

The sensor actually fitted is a GODIYMODULES "PWM DC5V Ultrasonic ranging
Sensor" (part PWM-DC5VULT-001). Its listing gives only: 5 V input, ≤15 mA,
blind zone 0–3 cm, range 3–420 cm, PWM output, four wires. There is no
datasheet, pin table or wire-colour map for it. The firmware follows the
closest documented relatives (DYP-ME007YY V2.0 PWM variant and DYP A02YYMW);
**none of this has been measured on the real unit yet**:

| Item | What the firmware does | Source / confidence |
|---|---|---|
| Trigger | idle high, 100 µs low pulse; the falling edge starts a measurement | both reference sheets trigger on a falling edge; idle level differs between them, unverified here |
| Trigger period | 100 ms between cycles, 5 cycles per sample, median taken | sheets ask for ≥60 / ≥70 ms |
| Echo | one high pulse; width timed from the GPIO edges with the 1 MHz system timer | reference sheets |
| Conversion | mm = width µs × 10 / 58, rounded | DYP (A02YYMW says /57.5, <1 % apart); no temperature compensation |
| Valid range | 30–4200 mm; below = `BlindZone`, above = `OutOfRange` | listing |
| No target | pulse ≥ 30 ms → `NoTarget` (sheets: fixed ≈35 ms pulse) | reference sheets |
| Timeouts | echo must rise within 100 ms of the trigger (`NoEcho`) and fall within 60 ms (`PulseTimeout`); echo already high before triggering → `EchoStuckHigh` | firmware choice |

All of these constants live in `crates/tank-core/src/level/pwm_echo.rs`. A
sample with no valid cycle publishes "no valid reading" and feeds the
state machine's sensor-fault path, exactly like the old UART path did.

The output mode of these modules is fixed at the factory (UART / PWM /
switch variants), so do not expect it to talk UART.

### Wiring (5 V supply, echo level-shifted)

The module runs on the board's **5V** pin (DevKitC-1 header J1 pin 14; on
USB it carries VBUS after an on-board Schottky diode, so expect ≈4.6–4.9 V).
ESP32-C6 GPIOs are 3.3 V only and **not 5 V tolerant** (absolute maximum
3.6 V), so the echo never goes straight to GPIO4.

| Module signal (DYP A02 order) | ESP32-C6 | Note |
|---|---|---|
| 1 VCC | 5V (J1-14) | listing: 5 V; DYP A02 sheet: 3.1–5.25 V |
| 2 GND | GND (J1-15) | |
| 3 trigger input ("RX") | **GPIO5** (J1-4), output, idles high | through the BSS138 shifter, or a 1 kΩ series resistor |
| 4 echo output ("TX") | **GPIO4** (J1-3), input, **no internal pull** | through a BSS138 shifter (any echo level), or a 10 kΩ / 20 kΩ divider (only if the echo is measured at 5 V) |

The firmware no longer enables the internal pull-down on GPIO4: a BSS138
board has a 10 kΩ pull-up on its 3.3 V side, and the ≈45 kΩ internal
pull-down would pull a high down to ≈2.7 V, too close to the C6's 2.475 V
VIH minimum. The shifter or divider sets the idle level instead
(`ECHO_INTERNAL_PULL_DOWN` in `pwm_echo.rs`; the level maths is a host test).
With a BSS138 board and the module unplugged, the echo reads high, so the
sample fails with `EchoStuckHigh`.

The module's echo voltage on a 5 V supply is **not documented**: DYP's A02
sheet says only "TTL level", and its A25 sheet says the TX/RX level is
0–3.3 V. A divider made for 5 V turns a 3.3 V echo into ≈2.2 V, below VIH,
so measure first or use the shifter. Wire colours: the DYP A02 sheet's
connector is red VCC, black GND, yellow RX (trigger), white TX (echo). That
is the reference family, not this part's documentation; check with a meter.
Step-by-step wiring and meter checks are in the farm docs vault
("Warren-well sensor 5V wiring").

GPIO4 and GPIO5 are ESP32-C6 strapping pins (MTMS / MTDI, JTAG source
select); that only matters when the JTAG-select eFuse is set, which it is
not by default (see the architecture doc §7).

BOOT button (GPIO9): press to open the BLE window.

## BLE service `7a1e0001-5a7e-4a6b-9b0e-2b4c6d8e0f10`

Advertised as the configured name or `tank-<last 4 of MAC>` for 5 min after
boot, on button press, and permanently while no WiFi SSID is set.

| UUID suffix | type | access | content |
|---|---|---|---|
| `…0002` | utf8 ≤32 | R/W | WiFi SSID |
| `…0003` | utf8 ≤64 | W | WiFi password |
| `…0004` | utf8 ≤128 | R/W | API URL |
| `…0005` | utf8 ≤64 | W | API token |
| `…0006` | 8 B LE | R/W | `empty_mm u16, full_mm u16, litres_per_mm f32` |
| `…0007` | 6 B LE | R/W | `sample_s u16, report_s u16, low_pct u8, critical_pct u8` |
| `…0008` | utf8 JSON ≤160 | R/notify | live status |
| `…0009` | u8 | W | 1 save+apply, 2 reboot, 3 calibrate full, 4 calibrate empty, 5 factory reset, 6 test report, 7 re-enrol |

### OTA service `7a1e0010-5a7e-4a6b-9b0e-2b4c6d8e0f10`

Protocol (commands, responses, flow control, resume) in
[docs/OTA.md §6](docs/OTA.md#6-ble-ota-protocol). Stays advertised while a new
image is on trial.

| UUID suffix | type | access | content |
|---|---|---|---|
| `…0011` | bytes ≤40 | W/notify | control: `01` BEGIN, `02` FINISH, `03` ABORT, `04` CONFIRM; responses `81`-`86` |
| `…0012` | bytes ≤244 | W no response | data: `u32 offset LE` + payload |
| `…0013` | utf8 JSON ≤180 | R/notify | `{"id","fw","code","img","ota","off","len","last","lc","err"}` |

## HTTP API (port 80)

| Method | Path | Body / result |
|---|---|---|
| GET | `/` | single-page UI |
| GET | `/api/status` | live level, state, network, server in use (`server_url`, `server_source` = `config`/`mdns`/`none`, `mdns_name`), firmware (`fw`, `fw_code`, `ota` block as in reports) |
| GET | `/api/config` | config with secrets masked |
| POST | `/api/config` | partial JSON (`ConfigPatch`), persists, reconnects WiFi if credentials changed |
| POST | `/api/command` | `{"command":"reboot\|calibrate_full\|calibrate_empty\|factory_reset\|test_report\|ble\|enroll\|save\|save_reconnect"}` |

## mDNS: finding the device and the server

While on WiFi the device answers multicast DNS for **`tank-xxxx.local`**
(`xxxx` = last four hex digits of its MAC, so this board is
`http://tank-ece4.local/`) and advertises the web UI as a `_http._tcp`
service with TXT `id=<device_id>`, `fw=<version>`, `path=/`. Phones and
laptops with Bonjour/Avahi resolve it directly; on Linux
`avahi-resolve -n tank-ece4.local` or `avahi-browse -rt _http._tcp`.

If the **server URL is left empty** (BLE `…0004`, web form, or no `API_URL` at
build time) the device browses for the farm app instead of waiting to be
told: it looks for a `_farmos._tcp` service, takes host and port from its SRV
record and the path prefix from the TXT record `base=`, resolves the host's
A record, and uses `http://<ip>:<port><base>` for enrolment and reports.
It asks every 5 s until it finds one, then re-checks every 5 min, and
immediately after a connection failure (so a server that moves is picked up
again). A configured URL always wins over discovery; IPv6 is ignored.

The Rails host advertises itself with Avahi. Drop this into
`/etc/avahi/services/farmos.service` (the farm app repo ships it as
`config/avahi/farmos.service`, and `bin/mdns` does the same without root for
development):

```xml
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name>farmos</name>
  <service>
    <type>_farmos._tcp</type>
    <port>4000</port>
    <txt-record>base=/api/v1</txt-record>
  </service>
</service-group>
```

Quick test without a file: `avahi-publish -s farmos _farmos._tcp 4000 base=/api/v1`.

## Report payload

See [`docs/PROTOCOL.md`](docs/PROTOCOL.md) for the full request/response
contract. A report looks like:

```json
{"device_id":"f0f5bd0bece4","boot_id":1810345540,"seq":3,"fw":"0.2.0","fw_code":2000,
 "ota":{"slot":0,"img":"valid","last":"none","last_code":null,"err":null,"n":0},"uptime_s":46,"rssi":-79,
 "level":{"distance_mm":196,"depth_mm":444,"percent":75.9,"litres":133.2,"state":"ok","event":null},
 "sampled_at_uptime_s":41,"sampled_at":1793465985}
```

## Known quirks (esp-radio 1.0.0-beta.1, ESP32-C6)

* With WiFi+BLE coexistence, **BLE does not transmit while the WiFi driver is
  idle**. The firmware therefore scans WiFi every 20 s while unprovisioned.
  Once connected, BLE advertises continuously.
* **WiFi power save is off.** With `PowerSaveMode::Minimum` the device stopped
  receiving frames from the test AP (and BLE went silent). Revisit on the real
  AP with a current measurement.
* The device does not answer ICMP ping (no ICMP socket); use HTTP to probe.
* **WiFi TX power is raised to 15 dBm.** The driver starts at 5 dBm
  (`set_max_tx_power` 20). At that level the board heard the AP at -57 to
  -66 dBm but could not be heard: every join failed with
  `AuthenticationExpired` or a handshake timeout. `WIFI_MAX_TX_POWER` in
  `src/app/wifi.rs` sets 60 (15 dBm); the driver docs report authentication
  failures on some hardware above roughly 65.
* **Open issue:** after running unprovisioned (BLE + periodic WiFi scans) for
  several hours the device went silent on both serial and BLE once. Under
  investigation with a long serial capture.

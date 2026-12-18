# snowmeter

Snow depth sensor: **Seeed XIAO ESP32C3** + **Benewake TF-Luna** LiDAR. The firmware is Rust
(esp-hal + Embassy) and reports to **Home Assistant over MQTT** with auto-discovery.
Diffs such as new snow in 24 h are computed in Home Assistant.

## Wiring

| TF-Luna pin | Signal    | XIAO ESP32C3                                       |
|-------------|-----------|----------------------------------------------------|
| 1           | +5 V      | 5V (USB power) or step-up output (battery test)    |
| 2           | RXD/SDA   | D6 / GPIO21 (UART1 TX)                             |
| 3           | TXD/SCL   | D7 / GPIO20 (UART1 RX)                             |
| 4           | GND       | GND                                                |
| 5           | config    | leave floating (UART mode)                         |
| 6           | multiplex | not connected                                      |

**SHT40** (enclosure temperature and humidity, I2C address 0x44):

| SHT40 | XIAO ESP32C3 |
|-------|--------------|
| VIN/VDD | 3V3 |
| GND   | GND |
| SDA   | D4 / GPIO6 |
| SCL   | D5 / GPIO7 |

Most SHT40 breakout boards include I2C pull-up resistors. A bare sensor needs 4.7–10 kΩ from SDA and SCL to 3V3.
The SHT40 is optional. The firmware looks for it once at boot; without it, `enc_temp`/`enc_hum` are left out of the state and the two enclosure entities are removed from Home Assistant. If a fitted sensor stops answering later, they read `null`.

- The TF-Luna needs 3.7–5.2 V and about 70 mA (150 mA peak). Its logic level is 3.3 V.
- Connect the Wi-Fi antenna to the U.FL connector.
- Battery: only the BAT+/BAT− pads on the back. Don't charge Li-ion below 0 °C, and the onboard charger has no temperature sensing.
- The TF-Luna works from −10 °C to 60 °C. Give it a hood.

## Build & flash

Build settings come from **environment variables at build time**. They are never stored in the
source tree:

```sh
export AP_PASSWORD=...   # setup portal password, 8-63 characters; optional: AP_NAME (default "snowmeter")
cargo run --release      # build, flash over USB, open the serial monitor (run it in the repo root)
```

The setup network name and password are copied into flash with the settings, so later firmware
(including releases, which are built without them) keeps using them. They can be changed in the
[setup portal](#wi-fi-setup).

Wi-Fi and MQTT can also be compiled in as defaults (`WIFI_SSID`, `WIFI_PASSWORD`, `MQTT_HOST`, and
optionally `MQTT_PORT`, `MQTT_USER`, `MQTT_PASSWORD`). They are used only until settings are saved in
the setup portal, which then take precedence.

Changing a variable triggers a rebuild automatically. Alternatively, put the values in
`.cargo/secrets.toml` (git-ignored, see `.cargo/secrets.toml.example`); variables already set in the
environment take precedence over that file.
Log level is set by `ESP_LOG` in `.cargo/esp-config.toml`.

The flash layout is in `partitions.csv` (two app slots for [OTA updates](#firmware-updates)).
`cargo run` flashes it with the app and resets the slot choice, so a USB flash always boots the
image just written. Devices flashed before OTA support need one USB flash to get the new layout;
their saved settings stay.

## Wi-Fi setup

Wi-Fi and MQTT settings are set from a phone, in a setup portal that the device opens as its own Wi-Fi network:

1. The portal opens on its own when no settings are stored yet, and when the device hasn't reached the
   MQTT broker for 10 minutes (no Wi-Fi, a changed Wi-Fi password, the broker moved or is down).
   To change settings while it works, press **Open setup portal** on the device in Home Assistant,
   or publish to `snowmeter/<id>/setup` (not retained).
   With access to the board, you can also **hold BOOT for 3 s** while it runs, then release it.
   Don't hold BOOT while pressing RESET or plugging in: that starts the ROM download mode instead.
2. On the phone, join the network **`<AP_NAME>-xxxxxx`** (the same suffix as the device id) with `AP_PASSWORD`.
3. The phone shows a "sign in to network" page. If it doesn't, open <http://192.168.4.1/>.
4. Pick your network, enter the password and the MQTT broker, and press **Save and restart**.

Password fields left empty keep the saved password, as long as the network name (for Wi-Fi), or
the broker address and user (for MQTT), stay the same. The *Setup network* section changes the
portal's own network name and password; an empty password keeps the current one. The MQTT address must be an IPv4 address or a
unicast DNS name, because mDNS `.local` names don't resolve.
Without any page request for 10 minutes, the portal restarts into normal mode and tries again, so a
device that went into the portal during a router or broker outage comes back by itself. No
measurements are published while the portal is open.

Settings are stored in the `nvs` flash partition (its address is printed at boot) and survive reflashing.
To delete them, so that the compiled-in defaults apply again:

```sh
espflash erase-region 0x9000 0x6000
```

Unit tests for the parser, filter, settings format and portal protocols run on the PC:

```sh
cd snowmeter-core && cargo test --target x86_64-unknown-linux-gnu
```

## Firmware updates

Releases are built, signed and published by GitHub Actions; devices install them over Wi-Fi from
Home Assistant.

- **In Home Assistant**, the device has a *Firmware* update entity: installed and latest version,
  a link to the release notes, and **Install** with a progress bar. *Check for firmware update*
  checks right away; otherwise the device checks 2 minutes after boot and every 12 hours.
- **On the device**, the update is only installed if the manifest's Ed25519 signature matches the
  public key compiled into the firmware (`ota-public-key.txt`), its version is newer than the
  running one, and the downloaded image has the signed size and SHA-256. The image goes into the
  unused app slot; the running one stays as a fallback.
- **Rollback**: a new image is on trial until it connects to the MQTT broker. If it restarts
  3 times before that (a crash restarts the device), or can't reach the broker for 10 minutes, the
  previous firmware is booted again.
- TLS certificates are not verified (no CA store on the device): the signature and the hash
  protect the update, and TLS is only there because GitHub serves files over HTTPS.

### Versions

Release versions come from the git tag (`v0.2.0` → `0.2.0`). Local builds report
`git describe --tags --dirty` (e.g. `0.2.0-3-g1a2b3c4-dirty`), which counts as `0.2.0`, so a
development build isn't "updated" back to the release it is based on.

### Publishing a release

1. Once: create the signing key with `tools/ota-keygen.sh`. It writes the private key to
   `~/.config/snowmeter/ota-signing-key.pem` and the public key to `ota-public-key.txt`. Commit the
   public key, and add the content of the private key as the repository secret **`OTA_SIGNING_KEY`**
   (*Settings → Secrets and variables → Actions*). Keep a backup of the private key: without it,
   new releases can only reach devices through a USB flash with a new public key.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`. The *Release* workflow builds the
   firmware with that version, signs it with `tools/sign-release.sh` (which also checks the key
   against `ota-public-key.txt`), and creates the GitHub release with `snowmeter.bin` and
   `snowmeter.manifest`.

The repository must be public, because devices download without credentials. The repository is
taken from `OTA_REPO` (`owner/name`) or from the `origin` remote at build time; without either,
update checks are off. Pre-releases and drafts are not offered to devices.

The *CI* workflow runs the core tests, clippy and a firmware build on every push and pull request.

### Testing with a local server

Set `OTA_BASE_URL=https://<pc>:<port>` at build time to fetch `snowmeter.manifest` and
`snowmeter.bin` from there instead of GitHub (any certificate works, see above):

```sh
espflash save-image --chip esp32c3 --partition-table partitions.csv \
  target/riscv32imc-unknown-none-elf/release/snowmeter snowmeter.bin
tools/sign-release.sh snowmeter.bin 0.2.0 ~/.config/snowmeter/ota-signing-key.pem > snowmeter.manifest
```

## How it works

- `sensor_task` reads TF-Luna frames at 100 Hz and discards bad checksums, low amplitude (< 100),
  saturation, and readings outside 10–900 cm. Every 30 s it takes the **median** of the last
  ≤256 valid readings, which filters out falling snowflakes.
- `wifi_task` keeps the station connected and reconnects when needed.
- `ota_task` checks the latest GitHub release and installs it on request (see [Firmware updates](#firmware-updates)).
- `button_task` polls BOOT (GPIO9) and restarts into the setup portal after it is held for 3 s and released.
- `main` checks every 30 s whether an MQTT session is up, and restarts into the setup portal after
  10 minutes without one.
- In portal mode (`portal.rs`) the device runs a WPA2 access point at 192.168.4.1, with a DHCP
  server, a DNS server that answers every name with 192.168.4.1, and an HTTP server. Phone
  connectivity checks get a redirect to the form, which makes the phone open it.
  The request to open the portal survives the restart in RTC memory.
- `mqtt_task` connects to the broker (MQTT 5), publishes discovery and availability
  (with LWT, the broker's "last will" message), and publishes a JSON state every 30 s:

  ```json
  {"depth":12.5,"distance":137,"amp":1840,"temp":3.1,"valid":98,"rssi":-61,"enc_temp":4.12,"enc_hum":71.3}
  ```

- **Calibration:** the ground distance and the sensor tilt are stored as **retained** MQTT messages on
  `snowmeter/<id>/ground` and `snowmeter/<id>/tilt`. The broker sends them back on every (re)connect, so no flash storage is used.

Topics (`<id>` = `snowmeter_xxxxxx` from the MAC address, printed at boot):

| Topic                                 | Direction | Content                      |
|---------------------------------------|-----------|------------------------------|
| `homeassistant/device/<id>/config`    | out, retained | HA discovery             |
| `snowmeter/<id>/status`               | out, retained | `online` / `offline`     |
| `snowmeter/<id>/state`                | out       | JSON above                   |
| `snowmeter/<id>/ground`               | out, retained | ground distance cm       |
| `snowmeter/<id>/ground/set`           | in        | set ground distance (cm)     |
| `snowmeter/<id>/tilt`                 | out, retained | sensor tilt from vertical (°) |
| `snowmeter/<id>/tilt/set`             | in        | set tilt, 0–60°              |
| `snowmeter/<id>/calibrate`            | in        | any payload: ground = current distance |
| `snowmeter/<id>/setup`                | in        | any payload, not retained: restart into the setup portal |
| `snowmeter/<id>/firmware`             | out       | update entity state (installed/latest version, progress) |
| `snowmeter/<id>/firmware/set`         | in        | `install` or `check`, not retained |

## Home Assistant

Requires the MQTT integration (e.g. the Mosquitto add-on) and HA 2024.11 or newer, for device-based discovery.
The device **Snow meter** then appears with *Snow depth*, *Enclosure temperature*/*humidity*, diagnostic sensors, a *Ground distance* number,
a *Sensor tilt* number, a *Calibrate ground* button, an *Open setup portal* button, and a
*Firmware* update entity with a *Check for firmware update* button.

**First setup:** mount the sensor over bare ground, wait for a reading, and press **Calibrate ground**.
Alternatively, enter the measured distance in *Ground distance*.

**Tilted mounting:** if the beam isn't vertical (e.g. aimed past an overhang), enter its angle from
vertical in *Sensor tilt*. Ground and current distance are both measured along the beam, so the
firmware multiplies their difference by cos(tilt). Calibrate at the final angle. Note that the measured
spot moves toward the point under the sensor as snow builds up, so that whole path should be
level ground that gets snow.

### Diffs

Add to `configuration.yaml`, or create the same thing as a *Statistics* helper in the UI:

```yaml
sensor:
  - platform: statistics
    name: "Snow change 24h"
    entity_id: sensor.snow_meter_snow_depth
    state_characteristic: change
    max_age:
      hours: 24

  - platform: statistics
    name: "Snow change 1h"
    entity_id: sensor.snow_meter_snow_depth
    state_characteristic: change
    max_age:
      hours: 1

  - platform: statistics
    name: "Snow depth max 24h"
    entity_id: sensor.snow_meter_snow_depth
    state_characteristic: value_max
    max_age:
      hours: 24
```

Long-term history (days, seasons) is kept automatically through `state_class: measurement`
and is visible in the *Statistics graph* card.

## Without Home Assistant

### Local broker

`broker/` holds a Mosquitto config for a local broker (anonymous access, trusted LAN only):

```sh
podman run -d --name snowmeter-mqtt --restart unless-stopped -p 1883:1883 \
  -v $PWD/broker/mosquitto.conf:/mosquitto/config/mosquitto.conf:Z,ro \
  -v $PWD/broker/data:/mosquitto/data:Z docker.io/library/eclipse-mosquitto:2
```

Retained settings (ground, tilt) persist in `broker/data/`. Use `127.0.0.1` rather than `localhost`
for clients on this host, because `localhost` resolves to IPv6 first and the container listens on IPv4 only.

Control the device directly:

```sh
mosquitto_sub -h 127.0.0.1 -t 'snowmeter/#' -v                              # watch everything
mosquitto_pub -h 127.0.0.1 -t snowmeter/<id>/ground/set -m 96               # ground distance, cm
mosquitto_pub -h 127.0.0.1 -t snowmeter/<id>/tilt/set -m 0                  # tilt, degrees
mosquitto_pub -h 127.0.0.1 -t snowmeter/<id>/calibrate -m PRESS             # ground = current reading
```

To set the ground under existing snow, measure the snow depth with a ruler and set
ground = current `distance` + ruler depth.

### Logging measurements

`tools/snowlog.py` (standard library only, uses `mosquitto_sub`) appends every state message to
`data/snowmeter-YYYY-MM.csv` and online/offline changes to `data/events-YYYY-MM.csv`:

```
time,device,depth_cm,distance_cm,amplitude,lidar_temp_c,valid_pct,rssi_dbm,enclosure_temp_c,enclosure_humidity_pct
2026-12-12T17:48:14+01:00,snowmeter_0496dc,7.0,89.0,6349,34.0,100,-65,16.88,25.8
```

Run it in the foreground with `tools/snowlog.py`, or permanently as a systemd user service:

```sh
cp tools/snowlog.service ~/.config/systemd/user/
systemctl --user enable --now snowlog
journalctl --user -u snowlog -f
```

Gaps in the timestamps mean the device was offline (see the events file).

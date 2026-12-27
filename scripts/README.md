# Scripts

Helper scripts for building, flashing, updating and debugging the pool controller. Run them from
anywhere; they find the repository themselves.

## Secrets: `.scripts/secret_environment.sh`

The scripts need the MQTT login, and can build a firmware image with initial Wi-Fi and MQTT
settings (`--with-config`). These live in **`.scripts/secret_environment.sh`**, the only file in `.scripts/`. That folder is
git-ignored, so the passwords are never committed.

Create it once from the template and fill in the values:

```bash
mkdir -p .scripts
cp scripts/secret_environment.template.sh .scripts/secret_environment.sh
chmod 600 .scripts/secret_environment.sh
```

| Variable | Meaning |
|---|---|
| `WIFI_SSID`, `WIFI_PW` | Wi-Fi network the controller joins (WPA2 personal) |
| `MQTT_URL` | Broker, e.g. `mqtt://192.168.1.10:1883` (`mqtts://` for TLS) |
| `MQTT_USER`, `MQTT_PW` | The controller's broker login (`pool-controller`, created by `server/setup.sh`) |
| `POOL_TZ` | Optional. POSIX time zone for the controller clock sync; default US Pacific |
| `SETUP_AP_PW` | Optional. Password of the setup network, always compiled in; default `pool-setup` |

## Controller settings

The controller keeps its Wi-Fi, MQTT and time zone settings in flash (NVS). OTA updates and normal
USB flashing keep them; `run.sh --erase` clears them.

**Setup page.** To enter or change the settings:

1. A controller without settings starts in setup mode by itself. Otherwise hold the board's BOOT
   button for 5 seconds while it runs, until the status LED turns purple, then let go.
2. Join the Wi-Fi network `pool-controller-setup` (password `pool-setup`, or `SETUP_AP_PW`).
3. The page should open by itself. If not, open <http://192.168.4.1/>.
4. Fill it in and press *Save and restart*.

Saved passwords are never shown. If there are saved settings, setup mode ends after 10 minutes
without use, or on a power cycle, and nothing changes. A Wi-Fi or broker outage never starts setup
mode: the controller keeps retrying. The pool panel runs on its own meanwhile.

**`--with-config`.** `run.sh` and `ota.sh` normally build an image without passwords. With this
option the image carries the values above, and a controller *without* saved settings saves them.
It never replaces saved settings. The first update from firmware that had the settings compiled in
needs it: `scripts/ota.sh --install --with-config`. If you forget it, the new image finds no
settings, opens setup mode, and rolls back after 5 minutes.

## MQTT tools

`ota.sh` and `bus-unknown-log.sh` use the Mosquitto command-line clients, `mosquitto_pub` and
`mosquitto_sub`. Installing them on the development machine is recommended, but optional:

```bash
sudo apt install mosquitto-clients
```

| Script | With the tools installed | Without them |
|---|---|---|
| `ota.sh` | Connects to the broker directly | Runs them over SSH in the server's `mosquitto` container |
| `bus-unknown-log.sh` | Connects to the broker directly | Runs them in a local `eclipse-mosquitto` container, so it needs Docker here |

The broker address and login come from the secrets file, so nothing else changes when the server
moves to another machine, apart from `MQTT_URL`. (The controller has its own copy; change that on
its setup page.) `ota.sh` needs SSH access to the server either way, to copy the image.

To watch the controller's messages by hand, from the repository root:

```bash
. .scripts/secret_environment.sh
mosquitto_sub -h <server> -u "$MQTT_USER" -P "$MQTT_PW" -v -t 'pool/#'      # with the tools
ssh <server> docker exec mosquitto \
  mosquitto_sub -u "$MQTT_USER" -P "'$MQTT_PW'" -v -t "'pool/#'"            # without them
```

## Scripts

| Script | What it does |
|---|---|
| `run.sh` | Build and flash over USB, then open the serial monitor |
| `ota.sh` | Build and send the firmware over Wi-Fi (OTA) |
| `bus-unknown-log.sh` | Log the bus frames the firmware doesn't decode; summarize them |
| `test.sh` | Run the tests and clippy for the host crates and the firmware |
| `serial-monitor.sh` | Print raw bytes from a serial port |
| `load-secrets.sh` | Loads the secrets file; sourced by the other scripts, not run directly |
| `secret_environment.template.sh` | Template for `.scripts/secret_environment.sh` |

### `run.sh`: flash over USB

```bash
scripts/run.sh            # build, flash, monitor (Ctrl-C to leave the monitor)
scripts/run.sh --erase    # erase the whole flash first
scripts/run.sh --with-config    # include the settings, for a controller that has none
```

Runs `cargo run --release` in `firmware/`, whose runner (`firmware/flash.sh`) flashes the
bootloader built by ESP-IDF (it supports OTA rollback) and `firmware/partitions.csv`. It always
writes the app to slot `ota_0` and resets the OTA boot selection.

Use `--erase` once when the partition layout changes, e.g. the first flash with OTA support.
It also clears the controller's settings. Other arguments go to `espflash flash`.

### `ota.sh`: update over Wi-Fi

```bash
scripts/ota.sh              # build, upload, offer the update; install it from Home Assistant
scripts/ota.sh --install    # ... and start the install now, following its progress
scripts/ota.sh --no-build   # offer the last build as it is
scripts/ota.sh --with-config    # include the settings, for a controller that has none
```

1. Builds the release firmware and converts it to an image (`espflash save-image`).
2. Copies the image over SSH to `$POOL_SERVER_DIR/firmware/` (from `server/.env`) on the MQTT host,
   where the LAN-only `firmware` container serves it on port 8070. Keeps the five newest images.
3. Publishes a retained offer on `pool/ota/available` with the version, URL and SHA-256.

Home Assistant then shows *Update available* under **Pool Controller → Firmware**. With
`--install` it also publishes `install` and waits up to 10 minutes for the controller to report
the new version.

One-time setup: SSH access to the MQTT host without a password, and there
`cd server && docker compose up -d firmware`. Optional environment: `OTA_SSH` (SSH destination;
default: the host in `MQTT_URL`; `local` if `server/` runs on this machine), `OTA_DIR` (image
folder there) and `OTA_BASE_URL` (its URL as the controller sees it; default
`http://<MQTT host>:8070`). See `docs/home-assistant-setup.md`, section 3.6, for how the update
and rollback work.

### `bus-unknown-log.sh`: record unknown bus traffic

```bash
scripts/bus-unknown-log.sh                     # follow and log (Ctrl-C to stop)
scripts/bus-unknown-log.sh --summary           # summarize all logs
scripts/bus-unknown-log.sh --summary FILE...   # summarize some logs
```

The controller publishes every frame it doesn't decode to `pool/bus/unknown`. In follow mode
the script reads them from the broker, which can be on another machine, and saves them on the
machine it runs on, for development. It appends each one, with its receive time, to
`$POOL_SERVER_DIR/logs/bus-unknown-<date>.log` (a new file each day, a few MB a day). It
reconnects if the broker restarts. To keep it running after logging out, use
`nohup scripts/bus-unknown-log.sh >/dev/null 2>&1 &` or tmux.

`--summary` groups frames by kind, source → destination, action and reason, busiest first, with
the first and last time seen and up to five distinct payloads. It doesn't need the broker.
Optional environment: `LOG_DIR`. See `docs/home-assistant-setup.md`, section 3.8, for the
message format.

### `test.sh`: checks

```bash
scripts/test.sh               # host tests + clippy, then firmware clippy
scripts/test.sh --host-only   # skip the firmware
```

Host part: `cargo test --workspace` and `cargo clippy --workspace --all-targets -D warnings`
for `pentair`, `provisioning`, `pentair-sniff` and `pentair-sim`. Firmware part: `cargo clippy --release` in
`firmware/`, which needs the ESP toolchain.

### `serial-monitor.sh`: raw serial bytes

```bash
scripts/serial-monitor.sh [PORT] [BAUD]   # default /dev/ttyUSB0 115200
```

Sets the port to raw mode and prints whatever arrives, e.g. from a USB-RS485 adapter (the
Pentair bus runs at 9600 baud). For the ESP32's log, `espflash monitor` or `run.sh` is better.

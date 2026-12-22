# Scripts

Helper scripts for building, flashing, updating and debugging the pool controller. Run them from
anywhere; they find the repository themselves.

## Secrets: `.scripts/secret_environment.sh`

The firmware has the Wi-Fi and MQTT settings compiled in, and the scripts need the MQTT login.
These live in **`.scripts/secret_environment.sh`**, the only file in `.scripts/`. That folder is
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

Changing a value needs a rebuild and a flash (`run.sh`) or an OTA update (`ota.sh`).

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
```

Runs `cargo run --release` in `firmware/`, whose runner (`firmware/flash.sh`) flashes the
bootloader built by ESP-IDF (it supports OTA rollback) and `firmware/partitions.csv`. It always
writes the app to slot `ota_0` and resets the OTA boot selection.

Use `--erase` once when the partition layout changes, e.g. the first flash with OTA support.
It also clears NVS. Other arguments go to `espflash flash`.

### `ota.sh`: update over Wi-Fi

```bash
scripts/ota.sh              # build, upload, offer the update; install it from Home Assistant
scripts/ota.sh --install    # ... and start the install now, following its progress
scripts/ota.sh --no-build   # offer the last build as it is
```

1. Builds the release firmware and converts it to an image (`espflash save-image`).
2. Copies the image to `$POOL_SERVER_DIR/firmware/` (from `server/.env`), which the LAN-only
   `firmware` container serves on port 8070. Keeps the five newest images.
3. Publishes a retained offer on `pool/ota/available` with the version, URL and SHA-256.

Home Assistant then shows *Update available* under **Pool Controller → Firmware**. With
`--install` it also publishes `install` and waits up to 10 minutes for the controller to report
the new version.

One-time setup: `cd server && docker compose up -d firmware`. Optional environment: `OTA_DIR`
(image folder) and `OTA_BASE_URL` (its URL as the controller sees it; default
`http://<MQTT host>:8070`). See `docs/home-assistant-setup.md`, section 3.6, for how the update
and rollback work.

### `bus-unknown-log.sh`: record unknown bus traffic

```bash
scripts/bus-unknown-log.sh                     # follow and log (Ctrl-C to stop)
scripts/bus-unknown-log.sh --summary           # summarize all logs
scripts/bus-unknown-log.sh --summary FILE...   # summarize some logs
```

The controller publishes every frame it doesn't decode to `pool/bus/unknown`. In follow mode
the script appends each one, with its receive time, to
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
for `pentair`, `pentair-sniff` and `pentair-sim`. Firmware part: `cargo clippy --release` in
`firmware/`, which needs the ESP toolchain and the secrets file.

### `serial-monitor.sh`: raw serial bytes

```bash
scripts/serial-monitor.sh [PORT] [BAUD]   # default /dev/ttyUSB0 115200
```

Sets the port to raw mode and prints whatever arrives, e.g. from a USB-RS485 adapter (the
Pentair bus runs at 9600 baud). For the ESP32's log, `espflash monitor` or `run.sh` is better.

The MQTT-using scripts run `mosquitto_pub` / `mosquitto_sub` from the host if installed,
otherwise from the `eclipse-mosquitto` Docker image.

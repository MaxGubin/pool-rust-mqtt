# Home Assistant setup

```
Pentair ⇄ RS-485 ⇄ ESP32-C6 ──MQTT──▶ Mosquitto (HA add-on) ─▶ Home Assistant ─┬─▶ HA phone app
                                                                              
```

The controller talks MQTT to a broker running inside Home Assistant (HA). It announces itself with
**MQTT Discovery**, so HA creates the entities automatically. HA then passes them to the phone app.
No cloud MQTT broker is needed, which also replaces HiveMQ Cloud Serverless (shut down 2026-12-31).

---

## 1. Install Home Assistant

You need an always-on machine on the same network as the pool controller.

> **This project uses Docker** (Home Assistant Container + the `eclipse-mosquitto` broker) on a Linux PC:
> see [`server/README.md`](../server/README.md). That setup replaces §1 and §2 below. There is no add-on store, so
> Mosquitto runs as its own container, and remote access uses Tailscale installed on the host (§5).
> The rest of this document applies unchanged.

| Hardware | Install |
|---|---|
| Raspberry Pi 4/5 (4 GB+, SSD or good A2 SD card) | Raspberry Pi Imager → *Other specific-purpose OS → Home assistants → Home Assistant OS* |
| Home Assistant Green / Yellow | Comes preinstalled |
| PC / NAS / Proxmox | HA OS VM image (see https://www.home-assistant.io/installation/) |

Use **Home Assistant OS**. Add-ons such as Mosquitto need it; the "Container" install has no add-on store.

1. Boot it, then open `http://homeassistant.local:8123` and complete onboarding.
2. In your router, give the HA machine a **DHCP reservation** (fixed IP), for example `192.168.1.10`.
   The ESP will connect to this address.

## 2. Install the MQTT broker (Mosquitto add-on)

1. **Settings → Add-ons → Add-on store → Mosquitto broker → Install**. Turn on *Start on boot* and *Watchdog*, then **Start**.
2. Create a login for the device: **Settings → People → Users → Add user**
   - Name `pool-controller`, username `pool-controller`, a strong password.
   - Turn on *Can only log in from the local network*. Leave *Administrator* off.
   - Mosquitto checks logins against HA users, so this user is now an MQTT account.
3. **Settings → Devices & services**: HA should offer **MQTT** as discovered. Click **Configure → Submit**.
   (If it doesn't appear: *Add integration → MQTT*, broker `core-mosquitto`, port 1883.)

Optional check: in **Settings → Devices & services → MQTT → Configure**, subscribe to `pool/#` to watch traffic.

## 3. Firmware changes

### 3.1 Broker configuration

Replace the `HIVEMQ_*` build variables with broker-neutral ones, and accept a full URL so local and
TLS brokers both work:

| Variable | Example |
|---|---|
| `MQTT_URL` | `mqtt://192.168.1.10:1883` |
| `MQTT_USER` | `pool-controller` |
| `MQTT_PW` | *(the password from step 2)* |

- Only set `crt_bundle_attach` when the URL starts with `mqtts://`. A plain local `mqtt://` connection has no TLS.
- Make `client_id` unique, for example `pool-controller-<mac>`.

### 3.2 Availability (Last Will)

With this, HA shows the entities as *unavailable* when the ESP is off, instead of keeping stale values.

- In `MqttClientConfiguration`, set `lwt` to topic `pool/availability`, payload `offline`, QoS 1, **retain = true**.
- Set the keep-alive to 30 s. The broker publishes `offline` after 1.5 times that without a message, so a dead
  controller shows up within about 45 s.
- On every `Connected` event, publish `online` to `pool/availability` (QoS 1, retained).

### 3.3 Topics

| Topic | Direction | Payload | Retain |
|---|---|---|---|
| `pool/availability` | ESP → HA | `online` / `offline` | yes |
| `pool/state` | ESP → HA | JSON (below) | yes |
| `pool/panel` | ESP → HA | JSON, link to the Pentair panel (below) | yes |
| `pool/circuit/<id>/set` | HA → ESP | `ON` / `OFF` | no |
| `pool/body/set` | HA → ESP | `Pool` / `Spa` / `Off` | no |
| `pool/diag` | ESP → HA | JSON bus counters, every 60 s | yes |
| `pool/command/result` | ESP → HA | JSON, failed commands only | no |
| `pool/bus/unknown` | ESP → logger | JSON, every undecoded bus frame (see 3.8) | no |
| `pool/ota/available` | PC → ESP | JSON release offer from `scripts/ota.sh` (see 3.6) | yes |
| `pool/ota/install` | HA → ESP | `install` | no |
| `pool/ota/state` | ESP → HA | JSON for the Firmware `update` entity | yes |

`pool/state` carries the temperatures and the ids of the circuits that are on:

```json
{"pool_on":true,"spa_on":false,"body":"Pool","circuits_on":[6,13],"water_temp":78,"air_temp":71,"solar_temp":0}
```

`pool/panel` tells whether the ESP can talk to the panel, e.g. `{"problem":true,"error":"no_status"}`. It is
published on a change, after an MQTT reconnect, and every 60 s. HA shows it as the diagnostic entity
*Pool Panel Connection* (*OK* / *Problem*, with `error` as an attribute). While there is a problem, the other
entities stay available but keep their last values.

| `error` | Meaning |
|---|---|
| `none` | Working |
| `no_status` | No status broadcast for 10 s: panel off, or RS-485 receive wiring |
| `no_replies` | The panel is heard but answers none of our requests: RS-485 transmit path |

- The ESP subscribes to `pool/circuit/+/set` with **QoS 1** and accepts only `ON` / `OFF`.
- Commands are refused until the circuit table has been read, and for circuits that are
  hidden or read-only. A refused command is logged, turns the status LED red for 10 s, and is published to
  `pool/command/result`, e.g. `{"circuit":4,"on":true,"outcome":"refused","reason":"no_circuit_table"}`
  (`reason`: `no_circuit_table`, `unknown_circuit`, `read_only` or `unknown_topic`).
- If the controller answers none of the circuit probe's requests, the ESP is hearing the bus but can't
  transmit (RS-485 module, DI wiring or DE/RE). The status LED stays red until a request is acknowledged.

### 3.4 Discovery messages

On every `Connected` event, the ESP publishes these **retained** messages (QoS 1). HA creates one device,
*Pool Controller*.

**Circuits come from the controller.** After the first status broadcast, the ESP asks the controller for
the definition of circuits 1–20 and for any custom names (actions 203 and 202), and publishes one entity per
used circuit, named as on the panel. On this panel:

| Circuit | Panel name | Entity |
|---|---|---|
| 1 | SPA | `binary_sensor` (read-only) |
| 2 | JETS | `switch` |
| 3, 11 | EDGE PUMP | `switch` "Edge Pump (3)", "Edge Pump (11)" |
| 4 | POOL LIGHT (IntelliBrite) | `light` |
| 5 | SPA LIGHT (IntelliBrite) | `light` |
| 6 | POOL | `binary_sensor` (read-only) |
| 7 | CLEANER | `switch` |
| 12 | EDGE PUMP2 (custom) | `switch` |
| 13 | YARD LIGHT | `light` |
| 14 | TREE LITES (custom) | `light` |

Rules (in `firmware/src/circuits.rs`):
- Circuits named "NOT USED" are hidden. So are circuits still named "AUX n", which nobody named and which are
  usually unwired (`HIDE_DEFAULT_AUX_NAMES`).
- A circuit is a `light` if its function is a light type, or its name contains LIGHT, LITES, LTS…; otherwise
  it's a `switch`.
- `READ_ONLY_CIRCUITS` (Pool and Spa by default) become `binary_sensor`s with no command topic, because they
  start the filter pump and switch valves. Empty the list to make them switches.
- Duplicate names get the circuit id appended.
- Hidden circuits get an empty retained config, which removes the entity from HA. So do the two entities from
  before circuit discovery (`light/.../light` and `switch/.../pump`). If the probe fails, the retained configs
  from the last successful run stay, and the probe retries every 5 minutes.

**Pool / Spa select** (`homeassistant/select/pool_controller/body/config`): options Pool, Spa and Off,
command topic `pool/body/set`, state `value_json.body`. The panel's Pool (6) and Spa (1) circuits share the pump
and the valves, so the ESP moves toward the selected option one step at a time, re-checking each status:

| Selected | Steps |
|---|---|
| Spa | Spa on. The controller turns Pool off and rotates the valves itself |
| Pool | Spa off if on. The controller usually brings Pool back after about 2 s; otherwise the ESP sends Pool on |
| Off | Spa off, then Pool off, repeated if needed: with the cleaner running, the first Pool off only stops the cleaner |

At most one command goes out every 3 s. If the target isn't reached within 30 s, or the panel is in service
mode, the ESP gives up and publishes `{"body":"Pool","outcome":"timed_out"}` (or `"rejected"`) to
`pool/command/result`. Pool and Spa stay read-only as individual circuits; the select is the way to switch them.

Circuit entity, e.g. `homeassistant/light/pool_controller/circuit_4/config`:
```json
{
  "name": "Pool Light",
  "unique_id": "pool_controller_circuit_4",
  "state_topic": "pool/state",
  "availability_topic": "pool/availability",
  "device": { "identifiers": ["pool_controller"], "name": "Pool Controller", "manufacturer": "DIY", "model": "ESP32-C6 Pentair bridge" },
  "command_topic": "pool/circuit/4/set",
  "state_value_template": "{{ 'ON' if 4 in value_json.circuits_on else 'OFF' }}"
}
```

`homeassistant/sensor/pool_controller/water_temp/config`
```json
{
  "name": "Pool Water Temperature",
  "unique_id": "pool_controller_water_temp",
  "device_class": "temperature",
  "state_class": "measurement",
  "unit_of_measurement": "°F",
  "state_topic": "pool/state",
  "value_template": "{{ value_json.water_temp }}",
  "availability_topic": "pool/availability",
  "device": { "identifiers": ["pool_controller"] }
}
```

`homeassistant/sensor/pool_controller/air_temp/config`: same as the water temperature sensor, with
`"name": "Pool Air Temperature"`, `"unique_id": "pool_controller_air_temp"`, `"value_template": "{{ value_json.air_temp }}"`.

`homeassistant/sensor/pool_controller/solar_temp/config`: same again, with
`"name": "Pool Solar Temperature"`, `"unique_id": "pool_controller_solar_temp"`, `"value_template": "{{ value_json.solar_temp }}"`.

Notes:
- Lights are MQTT **`light`** entities, not `switch`es, so Homei Assistant shows them as lights and
  "turn on the pool light" works.
- Pentair panels usually report °F. If yours is set to °C, change `unit_of_measurement`. HA converts
  to your display unit either way.
- To remove an entity, publish an empty retained payload to its config topic.
- Remove the placeholder `pool/temp` "78.5" publish from the main loop. The real values now come from `pool/state`.

### 3.5 Build and flash

Create `.scripts/secret_environment.sh` from `scripts/secret_environment.template.sh` (see
`scripts/README.md`), then:

```bash
scripts/run.sh           # builds, flashes over USB (firmware/flash.sh) and opens the monitor
```

USB flashing always writes the app to slot `ota_0` and resets the OTA boot selection. The **first**
flash after switching to the OTA partition layout must start from an erased chip:
`scripts/run.sh --erase`.

A controller without settings opens the Wi-Fi network `pool-controller-setup`, where you enter the
Wi-Fi and MQTT settings. See *Controller settings* in `scripts/README.md`, also for changing them.

### 3.6 Firmware updates over Wi-Fi

The flash holds two app slots (`firmware/partitions.csv`). An update is written to the slot that
isn't running, and the bootloader switches to it on restart.

One-time setup, on the machine running `server/`: start the LAN-only image server,
`cd server && docker compose up -d firmware` (port 8070). `ota.sh` copies images there over SSH. Don't forward that port or proxy it: images built `--with-config` contain the Wi-Fi and MQTT passwords.

Each update:

```bash
scripts/ota.sh               # build, copy the image to the server, offer it (retained MQTT)
```

Home Assistant then shows *Update available* on **Pool Controller → Firmware**. Press *Install*, or
run `scripts/ota.sh --install` to start it from the PC and follow the progress. The ESP downloads
the image, checks its length and SHA-256, switches slots and restarts (10–20 s without status; the
Pentair panel keeps running the pool on its own). The status LED is blue while it downloads.

The version is `<Cargo version>+<git commit>`, plus `.dirty.<build time>` for uncommitted changes.

**Rollback.** A new image starts *unconfirmed*. It confirms itself after MQTT has connected and it
has run for 60 s. If it crashes or restarts before that, or isn't confirmed within 5 minutes, the
bootloader goes back to the previous image. A broken RS-485 link doesn't roll back: another update
can fix it.

Anyone who can publish to the broker can install firmware, so keep the broker password-protected.

### 3.7 Controller clock

The ESP gets network time (SNTP, `pool.ntp.org`) and keeps the panel's clock right, since the panel
runs its schedules from it. After the first controller status once network time is available, and then
every 10,000 statuses (about 5.5 hours), it reads the panel's date and time. If they are more than a minute
off local time, it sets them and keeps the panel's own DST setting. Results are only logged
(`Clock sync: …`).

Local time is US Pacific by default. For another zone, set a POSIX TZ string when building, e.g.
`export POOL_TZ="EST5EDT,M3.2.0,M11.1.0"`.

### 3.8 Unknown bus traffic

Every frame the firmware doesn't decode is published to `pool/bus/unknown` (not retained), e.g.

```json
{"time":"2026-12-22T10:15:03","uptime_ms":5123,"kind":"A5","src":16,"dst":96,"action":4,"reason":"unknown_action","payload":"ff","frame":"ff00ffa50060100401ff0219"}
```

`reason` is `unknown_device`, `unknown_action` or `malformed` (malformed frames also have `error`).
`time` is null until network time is known. Expect about 2 a second on this bus: pump polling,
chlorinator traffic, action 109 broadcasts, and devices at addresses 17 and 64.

To record them for investigation:

```bash
scripts/bus-unknown-log.sh               # follow and log
scripts/bus-unknown-log.sh --summary     # counts per pattern, busiest first, with sample payloads
```

Logs go to `$POOL_SERVER_DIR/logs/bus-unknown-<date>.log` (a few MB a day), one
`<receive time> <JSON>` line per frame. To keep logging after you log out, run it with `nohup` or in tmux.

## 4. Check it in Home Assistant

1. **Settings → Devices & services → MQTT → Devices → Pool Controller**. It should list the circuits from the
   table above and the temperature sensors. The ESP log shows `Circuit probe complete: 20 circuit(s)` and
   `Circuit entities published: …`.
2. Toggle **Pool Light**. The ESP log should show `Received command on topic 'pool/circuit/4/set'`, then the
   SetCircuit and its ACK. The entity should follow the next `pool/state` update.
3. Unplug the ESP. After the broker keep-alive timeout (about a minute), the entities should become *unavailable*.

## 5. Phone access

1. Install the **Home Assistant** companion app (iOS / Android) and log in with your HA account.
2. For access away from home, pick one:
   - **Home Assistant Cloud (Nabu Casa)**: paid subscription, no network setup. It also covers step 6.
   - **Tailscale**: free. Install the *Tailscale* add-on in HA (HA OS), or Tailscale on the host machine
     (Docker install: no add-ons), plus the Tailscale app on your phone. Then use the host's Tailscale
     address as the external URL in the companion app.
   - Do **not** port-forward 8123 (HA) or 1883 (MQTT) on your router.

## 6. Example automations

Pump schedule (**Settings → Automations → Create → Edit in YAML**):

```yaml
alias: Pool pump daily schedule
triggers:
  - trigger: time
    at: "09:00:00"
    id: "on"
  - trigger: time
    at: "17:00:00"
    id: "off"
actions:
  - action: "switch.turn_{{ trigger.id }}"
    target:
      entity_id: switch.pool_pump
```

Alert when the controller goes offline:

```yaml
alias: Pool controller offline
triggers:
  - trigger: state
    entity_id: sensor.pool_water_temperature
    to: unavailable
    for: "00:10:00"
actions:
  - action: notify.mobile_app_<your_phone>
    data:
      message: "Pool controller has been offline for 10 minutes"
```

Alert when the controller can't talk to the panel (check the entity id in HA):

```yaml
alias: Pool panel connection problem
triggers:
  - trigger: state
    entity_id: binary_sensor.pool_controller_pool_panel_connection
    to: "on"
    for: "00:05:00"
actions:
  - action: notify.mobile_app_<your_phone>
    data:
      message: "Pool controller lost the panel: {{ state_attr(trigger.entity_id, 'error') }}"
```

The Pentair panel keeps its own interlocks (heater requires pump, freeze protection). Automations
should only send on/off requests and never try to bypass them.

## 7. Troubleshooting

| Symptom | Check |
|---|---|
| ESP log: MQTT connection refused / not authorized | Username and password match the HA user; the user is not admin-only; Mosquitto add-on log |
| Device doesn't appear in HA | Discovery messages are **retained** and exactly under `homeassistant/...`; JSON is valid (watch with MQTT *Listen to a topic* `homeassistant/#`) |
| Entities stay *unknown* | `pool/state` isn't being published. Usually the decoder isn't producing `Status` messages yet |
| Entities flip to *unavailable* | Wi-Fi drops, or ESP reboots (check the monitor for panics/resets) |
| Google says the device isn't responding | The entity is unavailable in HA, or wasn't re-synced: "Hey Google, sync my devices" |

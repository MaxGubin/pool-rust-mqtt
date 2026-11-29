# Home Assistant + Google Home setup

```
Pentair ⇄ RS-485 ⇄ ESP32-C6 ──MQTT──▶ Mosquitto (HA add-on) ─▶ Home Assistant ─┬─▶ HA phone app
                                                                                └─▶ Google Home
```

The controller talks MQTT to a broker running inside Home Assistant (HA). It announces itself with
**MQTT Discovery**, so HA creates the entities automatically. HA then passes them to the phone app and
Google Home. No cloud MQTT broker is needed, which also replaces HiveMQ Cloud Serverless (shut down 2026-12-31).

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
- On every `Connected` event, publish `online` to `pool/availability` (QoS 1, retained).

### 3.3 Topics

| Topic | Direction | Payload | Retain |
|---|---|---|---|
| `pool/availability` | ESP → HA | `online` / `offline` | yes |
| `pool/state` | ESP → HA | JSON (below) | yes |
| `pool/circuit/<id>/set` | HA → ESP | `ON` / `OFF` | no |
| `pool/body/set` | HA → ESP | `Pool` / `Spa` / `Off` | no |
| `pool/diag` | ESP → HA | JSON bus counters, every 60 s | yes |
| `pool/command/result` | ESP → HA | JSON, failed commands only | no |

`pool/state` carries the temperatures and the ids of the circuits that are on:

```json
{"pool_on":true,"spa_on":false,"body":"Pool","circuits_on":[6,13],"water_temp":78,"air_temp":71,"solar_temp":0}
```

- The ESP subscribes to `pool/circuit/+/set` with **QoS 1** and accepts only `ON` / `OFF`.
- Commands are refused (logged) until the circuit table has been read, and for circuits that are
  hidden or read-only.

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

Notes:
- Lights are MQTT **`light`** entities, not `switch`es, so Google Home shows them as lights and
  "turn on the pool light" works.
- Pentair panels usually report °F. If yours is set to °C, change `unit_of_measurement`. HA converts
  to your display unit either way.
- To remove an entity, publish an empty retained payload to its config topic.
- Remove the placeholder `pool/temp` "78.5" publish from the main loop. The real values now come from `pool/state`.

### 3.5 Build and flash

```bash
export MQTT_URL="mqtt://192.168.1.10:1883"
export MQTT_USER="pool-controller"
export MQTT_PW="..."
export WIFI_SSID="..." WIFI_PW="..."
cargo run --release      # flashes and opens the monitor
```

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

## 6. Google Home

### Option 1: Home Assistant Cloud (simplest)
1. **Settings → Home Assistant Cloud**: sign up and log in.
2. Turn on **Google Assistant**. Under **Settings → Voice assistants → Expose**, expose only
   *Pool Light*, *Pool Pump* and the temperature sensors.
   - For the pump, consider leaving *Require PIN / secure devices* on, or not exposing it, so
     the pump can't be switched by voice accidentally.
3. In the **Google Home app**: *Devices → Add → Works with Google Home →* search **Home Assistant Cloud by Nabu Casa** → sign in.
4. Assign the devices to a room (for example *Backyard*). Try: "Hey Google, turn on the pool light" or "What's the pool water temperature?"

### Option 2: Manual Google Assistant integration (free, more work)
You need a Google Cloud / Actions project, account linking, and a public HTTPS URL for HA.
Follow https://www.home-assistant.io/integrations/google_assistant/. Expect about an hour of setup, and the
integration can break when Google changes things.

## 7. Example automations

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

The Pentair panel keeps its own interlocks (heater requires pump, freeze protection). Automations
should only send on/off requests and never try to bypass them.

## 8. Troubleshooting

| Symptom | Check |
|---|---|
| ESP log: MQTT connection refused / not authorized | Username and password match the HA user; the user is not admin-only; Mosquitto add-on log |
| Device doesn't appear in HA | Discovery messages are **retained** and exactly under `homeassistant/...`; JSON is valid (watch with MQTT *Listen to a topic* `homeassistant/#`) |
| Entities stay *unknown* | `pool/state` isn't being published. Usually the decoder isn't producing `Status` messages yet |
| Entities flip to *unavailable* | Wi-Fi drops, or ESP reboots (check the monitor for panics/resets) |
| Google says the device isn't responding | The entity is unavailable in HA, or wasn't re-synced: "Hey Google, sync my devices" |

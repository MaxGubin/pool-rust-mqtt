//! MQTT topics, broker configuration and Home Assistant discovery.
//!
//! The controller talks to a local Mosquitto broker that Home Assistant also uses. On every
//! (re)connect it announces itself via MQTT Discovery, so Home Assistant creates the entities
//! automatically. See `docs/home-assistant-setup.md`.
//!
//! Circuits come from the controller's own configuration ([`CircuitTable`]): one entity per used
//! circuit, named as on the panel, with command topic `pool/circuit/<id>/set`.

use std::{sync::Mutex, time::Duration};

use esp_idf_svc::mqtt::client::{EspMqttClient, LwtConfiguration, MqttClientConfiguration, QoS};
use log::*;
use pentair::{
  AnyCommand, CircuitId, Clock, Frame, FrameKind, FramerStats, LinkStats, OtherReason, SetCircuit,
  TrafficStats, TxOutcome,
};
use provisioning::Settings;

use crate::{
  bus::EspClock,
  circuits::{Body, CircuitTable, EntityKind, MAX_CIRCUIT},
  clock_sync, ota,
  panel_status::TOPIC_PANEL,
};

/// Whether to publish the spa water temperature (status byte 15). Only meaningful on
/// dual-body systems (design doc, Decision 3).
pub const PUBLISH_SPA_TEMP: bool = false;

pub const TOPIC_AVAILABILITY: &str = "pool/availability";
pub const TOPIC_STATE: &str = "pool/state";
/// "Pool / Spa" select: payload `Pool`, `Spa` or `Off`.
pub const TOPIC_BODY_SET: &str = "pool/body/set";
/// Subscription for circuit commands: `pool/circuit/<id>/set` with payload `ON` / `OFF`.
pub const TOPIC_CIRCUIT_SET_FILTER: &str = "pool/circuit/+/set";
/// Discovery configs of the entities published before circuits were read from the controller.
/// Cleared once the circuit table is known.
const LEGACY_DISCOVERY_TOPICS: [&str; 2] = [
  "homeassistant/light/pool_controller/light/config",
  "homeassistant/switch/pool_controller/pump/config",
];
/// Bus diagnostics, retained JSON every 60 s.
pub const TOPIC_DIAG: &str = "pool/diag";
/// Failed commands (timed out / rejected / refused).
pub const TOPIC_COMMAND_RESULT: &str = "pool/command/result";
/// Every bus frame the firmware doesn't decode (unknown device or action, or malformed), as
/// JSON; not retained. About 2 per second on this bus. `scripts/bus-unknown-log.sh` logs them.
pub const TOPIC_BUS_UNKNOWN: &str = "pool/bus/unknown";

/// The broker publishes "offline" for us after 1.5 times this without a message, so Home Assistant
/// notices a dead controller within 45 s. The ESP-IDF default is 120 s (3 minutes).
const KEEP_ALIVE: Duration = Duration::from_secs(30);

const PAYLOAD_ONLINE: &[u8] = b"online";
const PAYLOAD_OFFLINE: &[u8] = b"offline";

/// Builds the client configuration. TLS (with the ESP-IDF CA bundle) is only enabled for
/// `mqtts://` URLs; a local `mqtt://` broker is used without TLS.
pub fn client_configuration<'a>(
  settings: &'a Settings,
  client_id: &'a str,
) -> MqttClientConfiguration<'a> {
  let use_tls = settings.mqtt_url.starts_with("mqtts://");
  MqttClientConfiguration {
    client_id: Some(client_id),
    keep_alive_interval: Some(KEEP_ALIVE),
    username: some_unless_empty(&settings.mqtt_user),
    password: some_unless_empty(&settings.mqtt_password),
    // If the controller drops off, the broker publishes "offline" so Home Assistant marks the
    // entities unavailable instead of showing stale values.
    lwt: Some(LwtConfiguration {
      topic: TOPIC_AVAILABILITY,
      payload: PAYLOAD_OFFLINE,
      qos: QoS::AtLeastOnce,
      retain: true,
    }),
    crt_bundle_attach: if use_tls { Some(esp_idf_svc::sys::esp_crt_bundle_attach) } else { None },
    ..Default::default()
  }
}

fn some_unless_empty(s: &str) -> Option<&str> {
  (!s.is_empty()).then_some(s)
}

/// Parses an on/off command payload. Anything other than `ON`/`OFF` is rejected rather than
/// silently treated as "off".
pub fn parse_switch_payload(payload: &[u8]) -> Option<bool> {
  match payload {
    b"ON" => Some(true),
    b"OFF" => Some(false),
    _ => None,
  }
}

/// `pool/circuit/<id>/set` → circuit id.
pub fn circuit_from_topic(topic: &str) -> Option<CircuitId> {
  let id = topic.strip_prefix("pool/circuit/")?.strip_suffix("/set")?;
  id.parse().ok().filter(|id| (1..=MAX_CIRCUIT).contains(id)).map(CircuitId)
}

/// Why a circuit command was refused.
#[derive(Debug)]
pub enum CommandRefused {
  /// Not a circuit command topic.
  UnknownTopic,
  /// Circuit table not read from the controller yet.
  NoCircuitTable,
  /// Circuit not shown (unused, hidden, or not reported by the controller).
  UnknownCircuit(CircuitId),
  /// Circuit is in `READ_ONLY_CIRCUITS`.
  ReadOnly(CircuitId),
}

/// Maps an MQTT command to a Pentair command, checked against the circuit table.
pub fn command_for(
  topic: &str,
  on: bool,
  table: Option<&CircuitTable>,
) -> Result<AnyCommand, CommandRefused> {
  let circuit = circuit_from_topic(topic).ok_or(CommandRefused::UnknownTopic)?;
  let table = table.ok_or(CommandRefused::NoCircuitTable)?;
  let entity = table.entity(circuit).ok_or(CommandRefused::UnknownCircuit(circuit))?;
  if entity.kind == EntityKind::ReadOnly {
    return Err(CommandRefused::ReadOnly(circuit));
  }
  Ok(AnyCommand::SetCircuit(SetCircuit { circuit, on }))
}

const DEVICE: &str = concat!(
  r#""device":{"identifiers":["pool_controller"],"name":"Pool Controller","manufacturer":"DIY","model":"ESP32-C6 Pentair bridge","sw_version":""#,
  env!("FIRMWARE_VERSION"),
  r#""}"#
);

/// Diagnostic sensors from `pool/diag`: (key, name).
const DIAG_SENSORS: [(&str, &str); 3] = [
  ("bad_checksum", "Bus Bad Checksums"),
  ("malformed", "Bus Malformed Frames"),
  ("tx_timed_out", "Bus Command Timeouts"),
];

/// Home Assistant discovery messages: (config topic, JSON payload).
fn discovery_messages() -> Vec<(String, String)> {
  let mut msgs: Vec<(String, String)> = [
    (
      "homeassistant/sensor/pool_controller/water_temp/config",
      format!(
        r#"{{"name":"Pool Water Temperature","unique_id":"pool_controller_water_temp","device_class":"temperature","state_class":"measurement","unit_of_measurement":"°F","state_topic":"{TOPIC_STATE}","value_template":"{{{{ value_json.water_temp }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
      ),
    ),
    (
      "homeassistant/sensor/pool_controller/air_temp/config",
      format!(
        r#"{{"name":"Pool Air Temperature","unique_id":"pool_controller_air_temp","device_class":"temperature","state_class":"measurement","unit_of_measurement":"°F","state_topic":"{TOPIC_STATE}","value_template":"{{{{ value_json.air_temp }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
      ),
    ),
    (
      "homeassistant/sensor/pool_controller/solar_temp/config",
      format!(
        r#"{{"name":"Pool Solar Temperature","unique_id":"pool_controller_solar_temp","device_class":"temperature","state_class":"measurement","unit_of_measurement":"°F","state_topic":"{TOPIC_STATE}","value_template":"{{{{ value_json.solar_temp }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
      ),
    ),
  ]
  .into_iter()
  .map(|(t, p)| (t.to_string(), p))
  .collect();

  let options: Vec<String> = Body::OPTIONS.iter().map(|b| format!(r#""{}""#, b.label())).collect();
  msgs.push((
    "homeassistant/select/pool_controller/body/config".to_string(),
    format!(
      r#"{{"name":"Pool / Spa","unique_id":"pool_controller_body","icon":"mdi:pool","command_topic":"{TOPIC_BODY_SET}","options":[{}],"state_topic":"{TOPIC_STATE}","value_template":"{{{{ value_json.body }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#,
      options.join(",")
    ),
  ));

  // Byte 15 is only meaningful on dual-body systems (design doc, Decision 3).
  if PUBLISH_SPA_TEMP {
    msgs.push((
      "homeassistant/sensor/pool_controller/spa_temp/config".to_string(),
      format!(
        r#"{{"name":"Spa Water Temperature","unique_id":"pool_controller_spa_temp","device_class":"temperature","state_class":"measurement","unit_of_measurement":"°F","state_topic":"{TOPIC_STATE}","value_template":"{{{{ value_json.spa_temp }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
      ),
    ));
  }

  // Link to the panel; see panel_status.rs. The error is shown as an attribute.
  msgs.push((
    "homeassistant/binary_sensor/pool_controller/panel_problem/config".to_string(),
    format!(
      r#"{{"name":"Pool Panel Connection","unique_id":"pool_controller_panel_problem","device_class":"problem","entity_category":"diagnostic","state_topic":"{TOPIC_PANEL}","value_template":"{{{{ 'ON' if value_json.problem else 'OFF' }}}}","json_attributes_topic":"{TOPIC_PANEL}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
    ),
  ));

  // Firmware update entity; see ota.rs.
  msgs.push((
    "homeassistant/update/pool_controller/firmware/config".to_string(),
    format!(
      r#"{{"name":"Firmware","unique_id":"pool_controller_firmware","device_class":"firmware","entity_category":"config","state_topic":"{}","command_topic":"{}","payload_install":"{}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#,
      ota::TOPIC_STATE,
      ota::TOPIC_INSTALL,
      ota::PAYLOAD_INSTALL
    ),
  ));

  for (key, name) in DIAG_SENSORS {
    msgs.push((
      format!("homeassistant/sensor/pool_controller/{key}/config"),
      format!(
        r#"{{"name":"{name}","unique_id":"pool_controller_{key}","entity_category":"diagnostic","state_class":"measurement","state_topic":"{TOPIC_DIAG}","value_template":"{{{{ value_json.{key} }}}}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}}}"#
      ),
    ));
  }
  msgs
}

/// Discovery configs for the circuits: (topic, payload). Shown circuits get a config; circuits
/// known to be hidden get an empty payload, which removes a stale entity (Home Assistant
/// deletes an entity whose retained config becomes empty). Circuits with no reply yet are left alone.
fn circuit_discovery_messages(table: &CircuitTable) -> Vec<(String, String)> {
  let topic = |kind: EntityKind, id: u8| {
    format!("homeassistant/{}/pool_controller/circuit_{id}/config", kind.component())
  };
  let mut msgs: Vec<(String, String)> =
    LEGACY_DISCOVERY_TOPICS.iter().map(|t| (t.to_string(), String::new())).collect();
  for e in table.entities() {
    let id = e.circuit.0;
    let name = e.name.replace('"', "'");
    let on = format!("{id} in value_json.circuits_on");
    let common = format!(
      r#""name":"{name}","unique_id":"pool_controller_circuit_{id}","state_topic":"{TOPIC_STATE}","availability_topic":"{TOPIC_AVAILABILITY}",{DEVICE}"#
    );
    let payload = match e.kind {
      EntityKind::Light => format!(
        r#"{{{common},"command_topic":"pool/circuit/{id}/set","state_value_template":"{{{{ 'ON' if {on} else 'OFF' }}}}"}}"#
      ),
      EntityKind::Switch => format!(
        r#"{{{common},"command_topic":"pool/circuit/{id}/set","value_template":"{{{{ 'ON' if {on} else 'OFF' }}}}"}}"#
      ),
      EntityKind::ReadOnly => format!(
        r#"{{{common},"device_class":"running","value_template":"{{{{ 'ON' if {on} else 'OFF' }}}}"}}"#
      ),
    };
    // The same circuit under another kind (e.g. it used to be a switch) is removed.
    for other in EntityKind::ALL.into_iter().filter(|k| *k != e.kind) {
      msgs.push((topic(other, id), String::new()));
    }
    msgs.push((topic(e.kind, id), payload));
  }
  for c in table.hidden() {
    for kind in EntityKind::ALL {
      msgs.push((topic(kind, c.0), String::new()));
    }
  }
  msgs
}

/// Publishes the circuit entities (and removes stale ones). Called when the table arrives or
/// changes, and after every reconnect.
pub fn publish_circuit_discovery(client: &mut EspMqttClient<'static>, table: &CircuitTable) {
  let entities = table.entities();
  for (topic, payload) in circuit_discovery_messages(table) {
    if let Err(err) = client.publish(&topic, QoS::AtLeastOnce, true, payload.as_bytes()) {
      error!("Failed to publish discovery config {}: {:?}", topic, err);
    }
  }
  let list: Vec<String> =
    entities.iter().map(|e| format!("{} {} ({:?})", e.circuit.0, e.name, e.kind)).collect();
  info!("Circuit entities published: {}", list.join(", "));
}

/// Publishes `payload` (retained if `retain`), logging failures.
pub fn publish(client: &Mutex<EspMqttClient<'static>>, topic: &str, retain: bool, payload: &str) {
  let result = match client.lock() {
    Ok(mut c) => c.publish(topic, QoS::AtMostOnce, retain, payload.as_bytes()).map(|_| ()),
    Err(_) => {
      error!("MQTT client mutex poisoned; dropping publish to {}", topic);
      return;
    }
  };
  if let Err(err) = result {
    error!("Failed to publish to {}: {:?}", topic, err);
  }
}

/// `pool/diag` payload from one reporting period's counters.
pub fn diag_json(framer: &FramerStats, traffic: &TrafficStats, link: &LinkStats) -> String {
  format!(
    r#"{{"frames_ok":{},"bad_checksum":{},"overlength":{},"runaway":{},"bytes_skipped":{},"decoded":{},"unknown_device":{},"unknown_action":{},"malformed":{},"patterns":{},"tx_sent":{},"tx_retries":{},"tx_acked":{},"tx_timed_out":{}}}"#,
    framer.frames_ok,
    framer.bad_checksum,
    framer.overlength,
    framer.runaway,
    framer.bytes_skipped,
    traffic.decoded,
    traffic.unknown_device,
    traffic.unknown_action,
    traffic.malformed,
    traffic.patterns.len(),
    link.sent,
    link.retries,
    link.acked,
    link.timed_out,
  )
}

/// `pool/bus/unknown` payload for an undecoded frame, e.g.
/// `{"time":"2026-12-22T10:15:03","uptime_ms":5123,"kind":"A5","src":16,"dst":96,"action":4,
/// "reason":"unknown_action","payload":"ff","frame":"ff00ffa50060100401ff0219"}`.
/// `time` is null until network time is known; `error` is added for malformed frames.
pub fn unknown_frame_json(frame: &Frame, reason: &OtherReason) -> String {
  let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
  let mut wire = [0u8; 96];
  let wire = frame.encode(&mut wire).map_or(String::new(), |n| hex(&wire[..n]));
  let h = frame.header;
  let kind = match h.kind {
    FrameKind::A5 => "A5",
    FrameKind::Chlorinator => "chlorinator",
  };
  let (reason, error) = match reason {
    OtherReason::UnknownDevice => ("unknown_device", String::new()),
    OtherReason::UnknownAction => ("unknown_action", String::new()),
    OtherReason::Malformed(e) => ("malformed", format!(r#","error":"{e}""#)),
  };
  let time = clock_sync::local_iso().map_or("null".to_string(), |t| format!(r#""{t}""#));
  format!(
    r#"{{"time":{time},"uptime_ms":{},"kind":"{kind}","src":{},"dst":{},"action":{},"reason":"{reason}"{error},"payload":"{}","frame":"{wire}"}}"#,
    EspClock.now_ms(),
    h.src.0,
    h.dst.0,
    h.action,
    hex(&frame.payload),
  )
}

/// `pool/command/result` payload for a finished command.
pub fn command_result_json(cmd: &AnyCommand, outcome: &TxOutcome) -> String {
  let (name, attempts) = match outcome {
    TxOutcome::Acked { attempts } => ("acked", *attempts),
    TxOutcome::TimedOut { attempts } => ("timed_out", *attempts),
    TxOutcome::Rejected => ("rejected", 0),
  };
  let what = match cmd {
    AnyCommand::SetCircuit(SetCircuit { circuit, on }) => {
      format!(r#""circuit":{},"on":{}"#, circuit.0, on)
    }
    AnyCommand::GetCircuitConfig(c) => format!(r#""get_circuit_config":{}"#, c.circuit.0),
    AnyCommand::GetCustomName(c) => format!(r#""get_custom_name":{}"#, c.slot),
    AnyCommand::GetDateTime(_) => r#""get_date_time":true"#.to_string(),
    AnyCommand::SetDateTime(c) => {
      let t = c.time;
      format!(
        r#""set_date_time":"{:04}-{:02}-{:02} {:02}:{:02}""#,
        t.full_year(),
        t.month,
        t.day,
        t.hour,
        t.minute
      )
    }
  };
  format!(r#"{{{what},"outcome":"{name}","attempts":{attempts}}}"#)
}

/// `pool/command/result` payload for a circuit command refused before it reached the bus.
pub fn refused_result_json(topic: &str, on: bool, why: &CommandRefused) -> String {
  let circuit = circuit_from_topic(topic).map_or("null".to_string(), |c| c.0.to_string());
  let reason = match why {
    CommandRefused::UnknownTopic => "unknown_topic",
    CommandRefused::NoCircuitTable => "no_circuit_table",
    CommandRefused::UnknownCircuit(_) => "unknown_circuit",
    CommandRefused::ReadOnly(_) => "read_only",
  };
  format!(r#"{{"circuit":{circuit},"on":{on},"outcome":"refused","reason":"{reason}"}}"#)
}

/// `pool/command/result` payload for a "Pool / Spa" selection that failed.
pub fn body_result_json(target: Body, reason: &str) -> String {
  format!(r#"{{"body":"{}","outcome":"{}"}}"#, target.label(), reason)
}

/// Runs after every (re)connect: subscribes to command topics, publishes discovery configs
/// (circuits too, if the table is known; otherwise the retained ones from last time stay) and
/// marks the controller online.
pub fn on_connected(client: &mut EspMqttClient<'static>, table: Option<&CircuitTable>) {
  for topic in [TOPIC_CIRCUIT_SET_FILTER, TOPIC_BODY_SET, ota::TOPIC_AVAILABLE, ota::TOPIC_INSTALL]
  {
    if let Err(err) = client.subscribe(topic, QoS::AtLeastOnce) {
      error!("Failed to subscribe to {}: {:?}", topic, err);
    }
  }

  for (topic, payload) in discovery_messages() {
    if let Err(err) = client.publish(&topic, QoS::AtLeastOnce, true, payload.as_bytes()) {
      error!("Failed to publish discovery config {}: {:?}", topic, err);
    }
  }

  if let Some(table) = table {
    publish_circuit_discovery(client, table);
  }

  if let Err(err) = client.publish(TOPIC_AVAILABILITY, QoS::AtLeastOnce, true, PAYLOAD_ONLINE) {
    error!("Failed to publish availability: {:?}", err);
  }
  ota::mark_state_dirty();
  info!("Subscriptions, discovery and availability published.");
}

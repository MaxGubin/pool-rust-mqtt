//! Circuit table read from the controller, and how each circuit appears in Home Assistant.
//!
//! The bus thread fills a [`CircuitTable`] at startup (`GetCircuitConfig` for circuits
//! 1..=[`MAX_CIRCUIT`], then `GetCustomName` for custom-named ones) and keeps it up to date when
//! the controller sends config replies later. The MQTT side turns it into discovery entities.

use std::collections::BTreeMap;

use pentair::{
  CircuitConfig, CircuitId, CircuitName, CircuitSet, CustomName, SetCircuit, builtin_circuit_name,
  name_suggests_light,
};

/// Highest circuit id queried at startup.
pub const MAX_CIRCUIT: u8 = 20;

/// Circuits shown read-only (binary sensor, no command topic). Pool and Spa start the filter
/// pump and switch valves; keep them off the phone until switching them is wanted.
/// Empty this list to make them switches.
pub const READ_ONLY_CIRCUITS: [CircuitId; 2] = [CircuitId::POOL, CircuitId::SPA];

/// Hide circuits still named "AUX n" (never named by the installer, usually unwired).
pub const HIDE_DEFAULT_AUX_NAMES: bool = true;

/// How a circuit is exposed to Home Assistant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntityKind {
  /// `light` entity (on/off): light function, or a name like "YARD LIGHT".
  Light,
  /// `switch` entity.
  Switch,
  /// `binary_sensor`: state only, see [`READ_ONLY_CIRCUITS`].
  ReadOnly,
}

impl EntityKind {
  /// Home Assistant component name used in the discovery topic.
  pub fn component(self) -> &'static str {
    match self {
      EntityKind::Light => "light",
      EntityKind::Switch => "switch",
      EntityKind::ReadOnly => "binary_sensor",
    }
  }

  /// Every kind, for clearing stale discovery configs.
  pub const ALL: [EntityKind; 3] = [EntityKind::Light, EntityKind::Switch, EntityKind::ReadOnly];
}

/// One circuit as a Home Assistant entity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entity {
  pub circuit: CircuitId,
  /// Display name, e.g. "Pool Light"; duplicates get the circuit id appended.
  pub name: String,
  pub kind: EntityKind,
}

/// What we know about the panel's circuits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CircuitTable {
  configs: BTreeMap<u8, CircuitConfig>,
  custom_names: BTreeMap<u8, String>,
}

impl CircuitTable {
  /// Records a circuit definition. Returns true if it changed the table.
  pub fn update_config(&mut self, c: CircuitConfig) -> bool {
    self.configs.insert(c.circuit.0, c) != Some(c)
  }

  /// Records a custom name. Returns true if it changed the table.
  pub fn update_name(&mut self, n: &CustomName) -> bool {
    let name = n.name.as_str().to_string();
    self.custom_names.insert(n.slot, name.clone()) != Some(name)
  }

  /// True once at least one circuit is known.
  pub fn is_empty(&self) -> bool {
    self.configs.is_empty()
  }

  /// Number of circuits whose definition is known.
  pub fn known(&self) -> usize {
    self.configs.len()
  }

  /// Custom name slots referenced by known circuits but not fetched yet.
  pub fn missing_name_slots(&self) -> Vec<u8> {
    let mut slots: Vec<u8> = self
      .configs
      .values()
      .filter_map(|c| match c.name {
        CircuitName::Custom(slot) if !self.custom_names.contains_key(&slot) => Some(slot),
        _ => None,
      })
      .collect();
    slots.sort_unstable();
    slots.dedup();
    slots
  }

  /// The panel's name for a circuit, upper case as stored ("POOL LIGHT", "TREE LITES").
  fn raw_name(&self, c: &CircuitConfig) -> String {
    match c.name {
      CircuitName::BuiltIn(i) => builtin_circuit_name(i).unwrap_or("CIRCUIT").to_string(),
      CircuitName::Custom(slot) => self
        .custom_names
        .get(&slot)
        .filter(|n| !n.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("CIRCUIT {}", c.circuit.0)),
    }
  }

  /// Whether a known circuit is exposed at all.
  fn shown(c: &CircuitConfig) -> bool {
    c.is_used() && !(HIDE_DEFAULT_AUX_NAMES && c.has_default_aux_name())
  }

  /// Entities for every shown circuit, by circuit id.
  pub fn entities(&self) -> Vec<Entity> {
    let shown: Vec<(&CircuitConfig, String)> = self
      .configs
      .values()
      .filter(|c| Self::shown(c))
      .map(|c| (c, title_case(&self.raw_name(c))))
      .collect();
    shown
      .iter()
      .map(|(c, name)| {
        let duplicate = shown.iter().filter(|(_, n)| n == name).count() > 1;
        let kind = if READ_ONLY_CIRCUITS.contains(&c.circuit) {
          EntityKind::ReadOnly
        } else if c.function.is_light() || name_suggests_light(name) {
          EntityKind::Light
        } else {
          EntityKind::Switch
        };
        Entity {
          circuit: c.circuit,
          name: if duplicate { format!("{name} ({})", c.circuit.0) } else { name.clone() },
          kind,
        }
      })
      .collect()
  }

  /// Circuits known to be hidden (unused, or default AUX names). Their discovery configs are
  /// cleared. Circuits not known (no reply yet) are neither shown nor cleared.
  pub fn hidden(&self) -> Vec<CircuitId> {
    self.configs.values().filter(|c| !Self::shown(c)).map(|c| c.circuit).collect()
  }

  /// The entity for `circuit`, if it is shown.
  pub fn entity(&self, circuit: CircuitId) -> Option<Entity> {
    self.entities().into_iter().find(|e| e.circuit == circuit)
  }
}

/// "EDGE PUMP2" → "Edge Pump2", "CHEM. FEEDER" → "Chem. Feeder".
fn title_case(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  let mut start = true;
  for ch in s.trim().chars() {
    if ch.is_alphabetic() {
      if start {
        out.extend(ch.to_uppercase());
      } else {
        out.extend(ch.to_lowercase());
      }
      start = false;
    } else {
      out.push(ch);
      start = ch == ' ' || ch == '-' || ch == '/';
    }
  }
  out
}

/// Which body of water the shared pump and valves serve (Home Assistant "Pool / Spa" select).
///
/// On this shared-body panel Pool (6) and Spa (1) exclude each other (`spa-switch.bin`):
/// Spa on turns Pool off; Spa off brings Pool back after ~2 s (valves rotating). The panel sends
/// nothing else: the controller moves the valves itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
  Pool,
  Spa,
  /// Both circuits off (filter pump stops).
  Off,
}

impl Body {
  /// Select options, in display order.
  pub const OPTIONS: [Body; 3] = [Body::Pool, Body::Spa, Body::Off];

  /// Option label, also the MQTT payload.
  pub fn label(self) -> &'static str {
    match self {
      Body::Pool => "Pool",
      Body::Spa => "Spa",
      Body::Off => "Off",
    }
  }

  /// Parses a `pool/body/set` payload.
  pub fn parse(payload: &[u8]) -> Option<Body> {
    Body::OPTIONS.into_iter().find(|b| b.label().as_bytes() == payload)
  }

  /// Current body from the status circuit bits. Spa wins if both bits are set.
  pub fn of(circuits: &CircuitSet) -> Body {
    if circuits.is_on(CircuitId::SPA) {
      Body::Spa
    } else if circuits.is_on(CircuitId::POOL) {
      Body::Pool
    } else {
      Body::Off
    }
  }

  /// The next command that moves `circuits` toward `self`, or `None` once it's reached.
  ///
  /// Never sends "Pool on" while Spa is on (the panel ignores it): Spa goes off first, then Pool
  /// is turned on if the controller didn't bring it back by itself. "Pool off" may need repeating:
  /// with the cleaner running, the first one only stops the cleaner (`pool-log.bin`, 145–154 s).
  pub fn next_step(self, circuits: &CircuitSet) -> Option<SetCircuit> {
    let spa = circuits.is_on(CircuitId::SPA);
    let pool = circuits.is_on(CircuitId::POOL);
    let set = |circuit, on| Some(SetCircuit { circuit, on });
    match self {
      Body::Spa if !spa => set(CircuitId::SPA, true),
      Body::Pool | Body::Off if spa => set(CircuitId::SPA, false),
      Body::Pool if !pool => set(CircuitId::POOL, true),
      Body::Off if pool => set(CircuitId::POOL, false),
      _ => None,
    }
  }
}

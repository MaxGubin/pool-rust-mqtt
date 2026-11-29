//! Configuration queries (IntelliTouch / EasyTouch).
//!
//! The controller doesn't broadcast its configuration. A device asks for item *X* by sending
//! action `192 + X` to the controller, which answers with action *X*. The indoor panel does this
//! at boot. This module covers the two items needed to discover circuits:
//!
//! | Request | Response | Contents |
//! |---|---|---|
//! | [`GetCircuitConfig`] (203, `[circuit]`) | [`CircuitConfig`] (11) | circuit function and name |
//! | [`GetCustomName`] (202, `[index]`) | [`CustomName`] (10) | user-defined circuit name |
//!
//! Byte layouts and the value tables come from nodejs-poolController (`EasyTouchBoard.ts`,
//! `CircuitMessage.ts`, `CustomNameMessage.ts`). They are not verified against our panel yet:
//! `pentair-sniff probe` prints raw values next to the decoded ones so mismatches show up.

use crate::{
  address::Address,
  command::Command,
  error::DecodeError,
  frame::{Frame, FrameKind, Header, Payload},
  message::{Decode, Message},
  status::CircuitId,
};

/// Offset added to a config action to form its request action (e.g. 11 → 203).
pub const REQUEST_OFFSET: u8 = 192;
/// Name indexes at or above this refer to custom names (`index - 200`).
pub const CUSTOM_NAME_BASE: u8 = 200;
/// Length of a custom name on the wire.
pub const CUSTOM_NAME_LEN: usize = 11;

/// What a circuit does (low 6 bits of byte 1 of action 11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitFunction {
  /// 0: generic on/off circuit.
  Generic,
  /// 1: spa (shared-body systems switch valves).
  Spa,
  /// 2: pool (runs the filter pump).
  Pool,
  /// 5: master cleaner.
  MasterCleaner,
  /// 7: plain light.
  Light,
  /// 9: SAm light.
  SamLight,
  /// 10: SAL light.
  SalLight,
  /// 11: Photon Generator.
  PhotonGen,
  /// 12: color wheel.
  ColorWheel,
  /// 13: valve.
  Valve,
  /// 14: spillway.
  Spillway,
  /// 15: floor cleaner.
  FloorCleaner,
  /// 16: IntelliBrite.
  IntelliBrite,
  /// 17: MagicStream.
  MagicStream,
  /// 19: not used.
  NotUsed,
  /// Any other value.
  Other(u8),
}

impl CircuitFunction {
  /// Decodes the function code (without the freeze bit).
  pub fn from_code(code: u8) -> Self {
    use CircuitFunction::*;
    match code {
      0 => Generic,
      1 => Spa,
      2 => Pool,
      5 => MasterCleaner,
      7 => Light,
      9 => SamLight,
      10 => SalLight,
      11 => PhotonGen,
      12 => ColorWheel,
      13 => Valve,
      14 => Spillway,
      15 => FloorCleaner,
      16 => IntelliBrite,
      17 => MagicStream,
      19 => NotUsed,
      n => Other(n),
    }
  }

  /// The function code.
  pub fn code(self) -> u8 {
    use CircuitFunction::*;
    match self {
      Generic => 0,
      Spa => 1,
      Pool => 2,
      MasterCleaner => 5,
      Light => 7,
      SamLight => 9,
      SalLight => 10,
      PhotonGen => 11,
      ColorWheel => 12,
      Valve => 13,
      Spillway => 14,
      FloorCleaner => 15,
      IntelliBrite => 16,
      MagicStream => 17,
      NotUsed => 19,
      Other(n) => n,
    }
  }

  /// True for every kind of light.
  pub fn is_light(self) -> bool {
    use CircuitFunction::*;
    matches!(
      self,
      Light | SamLight | SalLight | PhotonGen | ColorWheel | IntelliBrite | MagicStream
    )
  }
}

/// Bit in byte 1 of action 11: freeze protection enabled.
const FREEZE_BIT: u8 = 0x40;
/// Function code mask in byte 1 of action 11.
const FUNCTION_MASK: u8 = 0x3F;

/// A circuit's name: an entry of the panel's built-in name table, or a custom name slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitName {
  /// Index into the built-in table; see [`builtin_circuit_name`].
  BuiltIn(u8),
  /// Custom name slot (`name index - 200`); fetch it with [`GetCustomName`].
  Custom(u8),
}

impl CircuitName {
  /// Decodes byte 2 of action 11.
  pub fn from_index(index: u8) -> Self {
    if index >= CUSTOM_NAME_BASE {
      CircuitName::Custom(index - CUSTOM_NAME_BASE)
    } else {
      CircuitName::BuiltIn(index)
    }
  }

  /// The raw name index (byte 2 of action 11).
  pub fn index(self) -> u8 {
    match self {
      CircuitName::BuiltIn(i) => i,
      CircuitName::Custom(slot) => slot.saturating_add(CUSTOM_NAME_BASE),
    }
  }
}

/// Action 11 from the controller: one circuit's definition.
///
/// Payload: `[circuit, function | 0x40 freeze, name index, …]` (usually 5 bytes; the rest is
/// unused here).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CircuitConfig {
  /// The circuit described.
  pub circuit: CircuitId,
  /// What it does.
  pub function: CircuitFunction,
  /// Freeze protection enabled.
  pub freeze: bool,
  /// Its name.
  pub name: CircuitName,
}

impl CircuitConfig {
  /// Config action.
  pub const ACTION: u8 = 11;

  /// False for circuits the panel reports as not in use: function 19, or name
  /// "NOT USED" (index 0 or 53). Real panels report unused slots as `Generic` named "NOT USED".
  pub fn is_used(&self) -> bool {
    self.function != CircuitFunction::NotUsed
      && !matches!(self.name, CircuitName::BuiltIn(0) | CircuitName::BuiltIn(53))
  }

  /// True if the name is a built-in "AUX n" (index 3..=12), i.e. the installer never named it.
  /// Such circuits are often not wired to anything.
  pub fn has_default_aux_name(&self) -> bool {
    matches!(self.name, CircuitName::BuiltIn(3..=12))
  }

  /// Encodes the payload (used by simulators and tests).
  pub fn payload(&self) -> [u8; 5] {
    let f = self.function.code() & FUNCTION_MASK | if self.freeze { FREEZE_BIT } else { 0 };
    [self.circuit.0, f, self.name.index(), 0, 0]
  }
}

impl Decode for CircuitConfig {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.src == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let p = &frame.payload;
    if p.len() < 3 {
      return Err(DecodeError::TooShort { need: 3, got: p.len() });
    }
    Ok(CircuitConfig {
      circuit: CircuitId(p[0]),
      function: CircuitFunction::from_code(p[1] & FUNCTION_MASK),
      freeze: p[1] & FREEZE_BIT != 0,
      name: CircuitName::from_index(p[2]),
    })
  }
}

/// Action 10 from the controller: one custom name.
///
/// Payload: `[slot, 11 ASCII bytes]`, padded with NUL or spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomName {
  /// Custom name slot (0-based; name index 200 + slot).
  pub slot: u8,
  /// The name with padding removed. Non-printable bytes are replaced by `?`.
  pub name: heapless::String<CUSTOM_NAME_LEN>,
}

impl CustomName {
  /// Config action.
  pub const ACTION: u8 = 10;

  /// Encodes the payload (used by simulators and tests). Longer names are truncated.
  pub fn payload(&self) -> [u8; 1 + CUSTOM_NAME_LEN] {
    let mut p = [0u8; 1 + CUSTOM_NAME_LEN];
    p[0] = self.slot;
    for (dst, src) in p[1..].iter_mut().zip(self.name.bytes()) {
      *dst = src;
    }
    p
  }
}

impl Decode for CustomName {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.src == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let p = &frame.payload;
    if p.len() < 2 {
      return Err(DecodeError::TooShort { need: 2, got: p.len() });
    }
    let raw = &p[1..p.len().min(1 + CUSTOM_NAME_LEN)];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let mut name = heapless::String::new();
    for &b in &raw[..end] {
      let c = if (0x20..0x7F).contains(&b) { b as char } else { '?' };
      // Cannot fail: at most CUSTOM_NAME_LEN characters.
      let _ = name.push(c);
    }
    while name.ends_with(' ') {
      name.pop();
    }
    Ok(CustomName { slot: p[0], name })
  }
}

/// Asks the controller for a circuit's definition (action 203, payload `[circuit]`).
/// Completes when a [`CircuitConfig`] for the same circuit arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GetCircuitConfig {
  /// Circuit to describe.
  pub circuit: CircuitId,
}

impl Command for GetCircuitConfig {
  const ACTION: u8 = REQUEST_OFFSET + CircuitConfig::ACTION;

  fn payload(&self) -> Payload {
    Payload::from_slice(&[self.circuit.0]).unwrap_or_default()
  }

  fn is_response(&self, msg: &Message, _our_addr: Address) -> bool {
    // The reply's destination isn't checked: only the circuit id ties it to the request.
    matches!(msg, Message::CircuitConfig(c) if c.circuit == self.circuit)
  }
}

impl Decode for GetCircuitConfig {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.dst == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let Some(&id) = frame.payload.first() else {
      return Err(DecodeError::TooShort { need: 1, got: 0 });
    };
    Ok(GetCircuitConfig { circuit: CircuitId(id) })
  }
}

/// Asks the controller for a custom name (action 202, payload `[slot]`).
/// Completes when a [`CustomName`] for the same slot arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GetCustomName {
  /// Custom name slot (name index − 200).
  pub slot: u8,
}

impl Command for GetCustomName {
  const ACTION: u8 = REQUEST_OFFSET + CustomName::ACTION;

  fn payload(&self) -> Payload {
    Payload::from_slice(&[self.slot]).unwrap_or_default()
  }

  fn is_response(&self, msg: &Message, _our_addr: Address) -> bool {
    matches!(msg, Message::CustomName(n) if n.slot == self.slot)
  }
}

impl Decode for GetCustomName {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.dst == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let Some(&slot) = frame.payload.first() else {
      return Err(DecodeError::TooShort { need: 1, got: 0 });
    };
    Ok(GetCustomName { slot })
  }
}

/// True if a circuit name looks like a light ("YARD LIGHT", "TREE LITES", "CABANA LTS",
/// "STATUE LT", "WTRFL LGHT"). Panels often wire lights as `Generic` circuits, so the function
/// code alone misses them.
pub fn name_suggests_light(name: &str) -> bool {
  const WORDS: [&str; 7] = ["LIGHT", "LIGHTS", "LITE", "LITES", "LT", "LTS", "LGHT"];
  name
    .split(|c: char| !c.is_ascii_alphanumeric())
    .any(|w| WORDS.iter().any(|l| w.eq_ignore_ascii_case(l)))
}

/// Built-in circuit names of IntelliTouch / EasyTouch panels, by name index.
///
/// From nodejs-poolController's `EasyTouchBoard.ts`; **not verified on our panel**. A quick check:
/// by default circuit 1 is named "SPA" (72) and circuit 6 "POOL" (61).
pub fn builtin_circuit_name(index: u8) -> Option<&'static str> {
  const NAMES: [&str; 99] = [
    "NOT USED",
    "AERATOR",
    "AIR BLOWER",
    "AUX 1",
    "AUX 2",
    "AUX 3",
    "AUX 4",
    "AUX 5",
    "AUX 6",
    "AUX 7",
    "AUX 8",
    "AUX 9",
    "AUX 10",
    "BACKWASH",
    "BACK LIGHT",
    "BBQ LIGHT",
    "BEACH LIGHT",
    "BOOSTER PUMP",
    "BUG LIGHT",
    "CABANA LTS",
    "CHEM. FEEDER",
    "CHLORINATOR",
    "CLEANER",
    "COLOR WHEEL",
    "DECK LIGHT",
    "DRAIN LINE",
    "DRIVE LIGHT",
    "EDGE PUMP",
    "ENTRY LIGHT",
    "FAN",
    "FIBER OPTIC",
    "FIBER WORKS",
    "FILL LINE",
    "FLOOR CLNR",
    "FOGGER",
    "FOUNTAIN",
    "FOUNTAIN 1",
    "FOUNTAIN 2",
    "FOUNTAIN 3",
    "FOUNTAINS",
    "FRONT LIGHT",
    "GARDEN LTS",
    "GAZEBO LTS",
    "HIGH SPEED",
    "HI-TEMP",
    "HOUSE LIGHT",
    "JETS",
    "LIGHTS",
    "LOW SPEED",
    "LO-TEMP",
    "MALIBU LTS",
    "MIST",
    "MUSIC",
    "NOT USED",
    "OZONATOR",
    "PATH LIGHTS",
    "PATIO LTS",
    "PERIMETER L",
    "PG2000",
    "POND LIGHT",
    "POOL PUMP",
    "POOL",
    "POOL HIGH",
    "POOL LIGHT",
    "POOL LOW",
    "SAM",
    "POOL SAM 1",
    "POOL SAM 2",
    "POOL SAM 3",
    "SECURITY LT",
    "SLIDE",
    "SOLAR",
    "SPA",
    "SPA HIGH",
    "SPA LIGHT",
    "SPA LOW",
    "SPA SAL",
    "SPA SAM",
    "SPA WTRFLL",
    "SPILLWAY",
    "SPRINKLERS",
    "STREAM",
    "STATUE LT",
    "SWIM JETS",
    "WTR FEATURE",
    "WTR FEAT LT",
    "WATERFALL",
    "WATERFALL 1",
    "WATERFALL 2",
    "WATERFALL 3",
    "WHIRLPOOL",
    "WTRFL LGHT",
    "YARD LIGHT",
    "AUX EXTRA",
    "FEATURE 1",
    "FEATURE 2",
    "FEATURE 3",
    "FEATURE 4",
    "FEATURE 5",
  ];
  match index {
    0..=98 => Some(NAMES[index as usize]),
    99 => Some("FEATURE 6"),
    100 => Some("FEATURE 7"),
    101 => Some("FEATURE 8"),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::message::decode;

  fn from_controller(action: u8, payload: &[u8]) -> Message {
    decode(Frame::a5(1, Address::DEFAULT_BRIDGE, Address::CONTROLLER, action, payload).unwrap())
  }

  #[test]
  fn circuit_config() {
    let m = from_controller(11, &[2, 0x40 | 16, 63, 0, 0]);
    let want = CircuitConfig {
      circuit: CircuitId(2),
      function: CircuitFunction::IntelliBrite,
      freeze: true,
      name: CircuitName::BuiltIn(63),
    };
    assert_eq!(m, Message::CircuitConfig(want));
    assert_eq!(want.payload(), [2, 0x40 | 16, 63, 0, 0]);
    assert!(want.function.is_light());
  }

  #[test]
  fn circuit_config_custom_name_and_unknown_function() {
    let Message::CircuitConfig(c) = from_controller(11, &[9, 33, 203, 0, 0]) else { panic!() };
    assert_eq!(c.function, CircuitFunction::Other(33));
    assert_eq!(c.name, CircuitName::Custom(3));
    assert_eq!(c.name.index(), 203);
  }

  #[test]
  fn circuit_config_too_short() {
    assert!(from_controller(11, &[2, 7]).is_malformed());
  }

  #[test]
  fn function_codes_roundtrip() {
    for code in 0..64 {
      assert_eq!(CircuitFunction::from_code(code).code(), code);
    }
  }

  #[test]
  fn custom_name() {
    let m = from_controller(10, b"\x03GROTTO LT  ");
    let Message::CustomName(n) = m else { panic!("{m:?}") };
    assert_eq!(n.slot, 3);
    assert_eq!(n.name.as_str(), "GROTTO LT");
    let back = from_controller(10, &n.payload());
    assert_eq!(back, Message::CustomName(n));
  }

  #[test]
  fn custom_name_nul_padded_and_binary() {
    let Message::CustomName(n) = from_controller(10, b"\x00AB\x01C\0\0\0\0\0\0\0") else {
      panic!()
    };
    assert_eq!(n.name.as_str(), "AB?C");
  }

  #[test]
  fn requests() {
    let get = GetCircuitConfig { circuit: CircuitId(5) };
    assert_eq!(GetCircuitConfig::ACTION, 203);
    assert_eq!(&get.payload()[..], &[5]);
    let reply = from_controller(11, &[5, 0, 3, 0, 0]);
    assert!(get.is_response(&reply, Address::DEFAULT_BRIDGE));
    assert!(!GetCircuitConfig { circuit: CircuitId(6) }.is_response(&reply, Address(33)));

    let name = GetCustomName { slot: 1 };
    assert_eq!(GetCustomName::ACTION, 202);
    assert!(name.is_response(&from_controller(10, b"\x01X"), Address(33)));
    assert!(!name.is_response(&from_controller(10, b"\x02X"), Address(33)));
  }

  #[test]
  fn requests_decode_when_sent_to_the_controller() {
    let f = Frame::a5(1, Address::CONTROLLER, Address(32), 203, &[4]).unwrap();
    assert_eq!(
      decode(f),
      Message::GetCircuitConfig {
        from: Address(32),
        cmd: GetCircuitConfig { circuit: CircuitId(4) }
      }
    );
    let f = Frame::a5(1, Address::CONTROLLER, Address(32), 202, &[0]).unwrap();
    assert_eq!(
      decode(f),
      Message::GetCustomName { from: Address(32), cmd: GetCustomName { slot: 0 } }
    );
  }

  #[test]
  fn used_and_default_names() {
    let c = |f: u8, n: u8| CircuitConfig {
      circuit: CircuitId(1),
      function: CircuitFunction::from_code(f),
      freeze: false,
      name: CircuitName::from_index(n),
    };
    // From the real panel: unused slots are Generic + "NOT USED".
    assert!(!c(0, 0).is_used());
    assert!(!c(0, 53).is_used());
    assert!(!c(19, 46).is_used());
    assert!(c(0, 46).is_used());
    assert!(c(0, 200).is_used());
    assert!(c(0, 8).has_default_aux_name());
    assert!(!c(0, 92).has_default_aux_name());
  }

  #[test]
  fn light_names() {
    for n in ["YARD LIGHT", "TREE LITES", "CABANA LTS", "STATUE LT", "WTRFL LGHT", "pool light"] {
      assert!(name_suggests_light(n), "{n}");
    }
    for n in ["JETS", "EDGE PUMP2", "SALT", "LTD", "SPA", ""] {
      assert!(!name_suggests_light(n), "{n}");
    }
  }

  #[test]
  fn builtin_names() {
    assert_eq!(builtin_circuit_name(61), Some("POOL"));
    assert_eq!(builtin_circuit_name(72), Some("SPA"));
    assert_eq!(builtin_circuit_name(63), Some("POOL LIGHT"));
    assert_eq!(builtin_circuit_name(101), Some("FEATURE 8"));
    assert_eq!(builtin_circuit_name(150), None);
  }
}

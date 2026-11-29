//! Controller status broadcast (action 2).

use crate::{
  address::Device,
  error::DecodeError,
  frame::{Frame, FrameKind, Header},
  message::Decode,
};

/// A circuit number as used by the panel: 1 = Spa, 6 = Pool on EasyTouch/IntelliTouch.
/// The rest depend on the panel's configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CircuitId(pub u8);

impl CircuitId {
  /// Spa circuit.
  pub const SPA: CircuitId = CircuitId(1);
  /// Pool circuit (runs the filter pump).
  pub const POOL: CircuitId = CircuitId(6);
}

/// Highest circuit id carried by the status bitmap (5 bytes × 8 bits).
const MAX_CIRCUIT: u8 = 40;

/// Set of circuits that are on, decoded from status payload bytes 2..=6.
/// Bit `id - 1` set means circuit `id` is on. Supports ids 1..=40.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CircuitSet(u64);

impl CircuitSet {
  /// Builds a set from the five bitmap bytes (payload bytes 2..=6).
  pub fn from_bitmap(bytes: [u8; 5]) -> Self {
    let mut bits = 0u64;
    for (i, b) in bytes.iter().enumerate() {
      bits |= (*b as u64) << (8 * i);
    }
    CircuitSet(bits)
  }

  /// Raw bits (bit `id - 1` = circuit `id`).
  pub fn bits(&self) -> u64 {
    self.0
  }

  /// Whether circuit `id` is on. Ids outside 1..=40 are never on.
  pub fn is_on(&self, id: CircuitId) -> bool {
    (1..=MAX_CIRCUIT).contains(&id.0) && self.0 & (1 << (id.0 - 1)) != 0
  }

  /// Iterates over the circuits that are on, in ascending order.
  pub fn iter_on(&self) -> impl Iterator<Item = CircuitId> {
    let set = *self;
    (1..=MAX_CIRCUIT).map(CircuitId).filter(move |&id| set.is_on(id))
  }

  /// Circuits whose state differs between `self` and `other`, for change detection.
  pub fn changed(&self, other: &CircuitSet) -> CircuitSet {
    CircuitSet(self.0 ^ other.0)
  }
}

/// Temperature units configured on the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempUnits {
  /// °F (bit 0x04 of status byte 9 clear).
  Fahrenheit,
  /// °C (bit 0x04 of status byte 9 set).
  Celsius,
}

/// A temperature exactly as reported by the panel, in its configured units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Temperature {
  /// Raw value.
  pub value: u8,
  /// Units the value is in.
  pub units: TempUnits,
}

/// Mode flags from status byte 9.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelMode {
  /// `0x01`: service mode (panel locally controlled, our commands are ignored).
  pub service: bool,
  /// `0x80`: timeout mode.
  pub timeout: bool,
  /// `0x08`: freeze protection active.
  pub freeze_protection: bool,
}

/// Heater state per body, from status byte 11 (low nibble pool, high nibble spa).
///
/// Values follow njsPC's EasyTouch map (0 off, 1 heater, 2 cooling, 3 solar, 4 heat pump, 5 dual).
/// The generic njsPC map swaps 2 and 3, so verify against the panel display before relying on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeatStatus {
  /// 0.
  Off,
  /// 1.
  Heater,
  /// 2.
  Cooling,
  /// 3.
  Solar,
  /// 4.
  HeatPump,
  /// 5.
  Dual,
  /// Any other nibble value.
  Other(u8),
}

impl HeatStatus {
  /// Maps a 4-bit value from status byte 11.
  pub fn from_nibble(n: u8) -> Self {
    match n {
      0 => HeatStatus::Off,
      1 => HeatStatus::Heater,
      2 => HeatStatus::Cooling,
      3 => HeatStatus::Solar,
      4 => HeatStatus::HeatPump,
      5 => HeatStatus::Dual,
      n => HeatStatus::Other(n),
    }
  }
}

/// Decoded controller status broadcast (A5, src 16, dst 15, action 2, 29 bytes on this panel).
///
/// Byte map (payload offsets), confirmed against nodejs-poolController:
///
/// | Byte | Field |
/// |---|---|
/// | 0, 1 | `hour`, `minute` |
/// | 2..=6 | `circuits` |
/// | 9 | `mode`, `units` (bit 0x04 set = Celsius) |
/// | 10 | `valve` (raw) |
/// | 11 | `pool_heat`, `spa_heat` |
/// | 12 | `delay` (`& 0x3F`) |
/// | 14 | `water` |
/// | 15 | `spa_water` (always decoded; only meaningful on dual-body systems) |
/// | 18 | `air` |
/// | 19 | `solar` |
/// | 22 | `heat_mode` (raw `& 0x33`, decoding deferred) |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerStatus {
  /// Panel clock, hour.
  pub hour: u8,
  /// Panel clock, minute.
  pub minute: u8,
  /// Circuits that are on.
  pub circuits: CircuitSet,
  /// Service / timeout / freeze flags.
  pub mode: PanelMode,
  /// Units of every temperature in this status.
  pub units: TempUnits,
  /// Pool water temperature (sensor 1).
  pub water: Temperature,
  /// Byte 15, always decoded. The firmware decides whether to publish it (single-body systems
  /// report a meaningless value here).
  pub spa_water: Temperature,
  /// Air temperature.
  pub air: Temperature,
  /// Solar temperature (sensor 1).
  pub solar: Temperature,
  /// Pool (body 1) heater state.
  pub pool_heat: HeatStatus,
  /// Spa (body 2) heater state.
  pub spa_heat: HeatStatus,
  /// Raw heat mode bits (`& 0x33`).
  pub heat_mode: u8,
  /// Delay (`& 0x3F`).
  pub delay: u8,
  /// Raw valve state.
  pub valve: u8,
}

/// Minimum payload length: covers byte 22.
const STATUS_MIN_LEN: usize = 23;

impl Decode for ControllerStatus {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5 && header.src.device() == Device::Controller && header.action == 2
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let p = &frame.payload;
    if p.len() < STATUS_MIN_LEN {
      return Err(DecodeError::TooShort { need: STATUS_MIN_LEN, got: p.len() });
    }
    let units = if p[9] & 0x04 != 0 { TempUnits::Celsius } else { TempUnits::Fahrenheit };
    let temp = |value: u8| Temperature { value, units };
    Ok(ControllerStatus {
      hour: p[0],
      minute: p[1],
      circuits: CircuitSet::from_bitmap([p[2], p[3], p[4], p[5], p[6]]),
      mode: PanelMode {
        service: p[9] & 0x01 != 0,
        timeout: p[9] & 0x80 != 0,
        freeze_protection: p[9] & 0x08 != 0,
      },
      units,
      water: temp(p[14]),
      spa_water: temp(p[15]),
      air: temp(p[18]),
      solar: temp(p[19]),
      pool_heat: HeatStatus::from_nibble(p[11] & 0x0F),
      spa_heat: HeatStatus::from_nibble(p[11] >> 4),
      heat_mode: p[22] & 0x33,
      delay: p[12] & 0x3F,
      valve: p[10],
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::address::Address;

  fn status_frame(payload: &[u8]) -> Frame {
    Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, payload).unwrap()
  }

  fn base() -> [u8; 29] {
    [0u8; 29]
  }

  #[test]
  fn too_short() {
    let f = status_frame(&[0; 10]);
    assert_eq!(ControllerStatus::decode(&f), Err(DecodeError::TooShort { need: 23, got: 10 }));
    assert!(ControllerStatus::decode(&status_frame(&[0; 23])).is_ok());
  }

  #[test]
  fn clock_bytes_0_1() {
    let mut p = base();
    p[0] = 14;
    p[1] = 35;
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    assert_eq!((s.hour, s.minute), (14, 35));
  }

  #[test]
  fn circuits_bytes_2_to_6() {
    let mut p = base();
    p[2] = 0b0010_0001; // circuits 1 and 6
    p[3] = 0b0000_0001; // circuit 9
    p[6] = 0b1000_0000; // circuit 40
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    let on: std::vec::Vec<u8> = s.circuits.iter_on().map(|c| c.0).collect();
    assert_eq!(on, [1, 6, 9, 40]);
    assert!(s.circuits.is_on(CircuitId::SPA));
    assert!(s.circuits.is_on(CircuitId::POOL));
  }

  #[test]
  fn mode_and_units_byte_9() {
    let mut p = base();
    p[9] = 0x01 | 0x80 | 0x08 | 0x04;
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    assert_eq!(s.mode, PanelMode { service: true, timeout: true, freeze_protection: true });
    assert_eq!(s.units, TempUnits::Celsius);
    assert_eq!(s.water.units, TempUnits::Celsius);
    p[9] = 0;
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    assert_eq!(s.mode, PanelMode::default());
    assert_eq!(s.units, TempUnits::Fahrenheit);
  }

  #[test]
  fn valve_byte_10() {
    let mut p = base();
    p[10] = 0x53;
    assert_eq!(ControllerStatus::decode(&status_frame(&p)).unwrap().valve, 0x53);
  }

  #[test]
  fn heat_byte_11() {
    let mut p = base();
    p[11] = 0x31; // spa solar, pool heater
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    assert_eq!(s.pool_heat, HeatStatus::Heater);
    assert_eq!(s.spa_heat, HeatStatus::Solar);
    p[11] = 0x09;
    assert_eq!(
      ControllerStatus::decode(&status_frame(&p)).unwrap().pool_heat,
      HeatStatus::Other(9)
    );
  }

  #[test]
  fn delay_byte_12() {
    let mut p = base();
    p[12] = 0xC5;
    assert_eq!(ControllerStatus::decode(&status_frame(&p)).unwrap().delay, 0x05);
  }

  #[test]
  fn temperatures_bytes_14_15_18_19() {
    let mut p = base();
    p[14] = 78;
    p[15] = 101;
    p[18] = 65;
    p[19] = 90;
    let s = ControllerStatus::decode(&status_frame(&p)).unwrap();
    assert_eq!(s.water.value, 78);
    assert_eq!(s.spa_water.value, 101);
    assert_eq!(s.air.value, 65);
    assert_eq!(s.solar.value, 90);
  }

  #[test]
  fn heat_mode_byte_22() {
    let mut p = base();
    p[22] = 0xFF;
    assert_eq!(ControllerStatus::decode(&status_frame(&p)).unwrap().heat_mode, 0x33);
  }

  #[test]
  fn circuit_set_boundaries() {
    for id in [1u8, 8, 9, 40] {
      let set = CircuitSet(1 << (id - 1));
      assert!(set.is_on(CircuitId(id)), "id {id}");
      assert_eq!(set.iter_on().map(|c| c.0).collect::<std::vec::Vec<_>>(), [id]);
    }
    let set = CircuitSet(u64::MAX);
    assert!(!set.is_on(CircuitId(0)));
    assert!(!set.is_on(CircuitId(41)));
    assert_eq!(set.iter_on().count(), 40);
  }

  #[test]
  fn circuit_set_changed() {
    let a = CircuitSet::from_bitmap([0b11, 0, 0, 0, 0]);
    let b = CircuitSet::from_bitmap([0b10, 0b1, 0, 0, 0]);
    let diff: std::vec::Vec<u8> = a.changed(&b).iter_on().map(|c| c.0).collect();
    assert_eq!(diff, [1, 9]);
  }

  #[test]
  fn matches_only_controller_action_2() {
    let ok = Header {
      kind: FrameKind::A5,
      sub: 1,
      dst: Address::BROADCAST,
      src: Address::CONTROLLER,
      action: 2,
    };
    assert!(ControllerStatus::matches(&ok));
    assert!(!ControllerStatus::matches(&Header { action: 1, ..ok }));
    assert!(!ControllerStatus::matches(&Header { src: Address(96), ..ok }));
    assert!(!ControllerStatus::matches(&Header { kind: FrameKind::Chlorinator, ..ok }));
  }
}

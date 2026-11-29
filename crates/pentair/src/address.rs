//! Bus addresses and device classification.

/// A raw bus address as it appears in the DST/SRC header bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Address(pub u8);

impl Address {
  /// 0x0F: frames sent to every device (controller status, clock, …).
  pub const BROADCAST: Address = Address(0x0F);
  /// 0x10: the main controller (EasyTouch / IntelliTouch / SunTouch).
  pub const CONTROLLER: Address = Address(0x10);
  /// 0x21 (33): default address for this bridge, same as nodejs-poolController.
  /// 0x20 (32) is the wired indoor panel on this bus. Don't use it.
  pub const DEFAULT_BRIDGE: Address = Address(0x21);

  /// Classifies the address into a device family. See [`Device`].
  pub const fn device(self) -> Device {
    match self.0 {
      12 => Device::Valve,
      15 => Device::Broadcast,
      16 => Device::Controller,
      a @ 32..=35 => Device::Remote(a - 32),
      a @ 96..=111 => Device::Pump(a - 95),
      a @ 112..=127 => Device::Heater(a - 111),
      a @ 144..=158 => Device::IntelliChem(a - 143),
      a => Device::Unknown(a),
    }
  }
}

/// Device family, derived purely from the address range.
///
/// Classification follows nodejs-poolController. Ranges are inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
  /// 15.
  Broadcast,
  /// 16.
  Controller,
  /// 32..=35, index 0..=3 (wired panel, wireless, ScreenLogic, bridge).
  Remote(u8),
  /// 12.
  Valve,
  /// 96..=111, pump number 1..=16.
  Pump(u8),
  /// 112..=127, heater number 1..=16.
  Heater(u8),
  /// 144..=158, unit 1..=15.
  IntelliChem(u8),
  /// Anything else (17, 18, 19, … are seen on this bus).
  Unknown(u8),
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn range_boundaries() {
    let table = [
      (11, Device::Unknown(11)),
      (12, Device::Valve),
      (13, Device::Unknown(13)),
      (14, Device::Unknown(14)),
      (15, Device::Broadcast),
      (16, Device::Controller),
      (17, Device::Unknown(17)),
      (31, Device::Unknown(31)),
      (32, Device::Remote(0)),
      (33, Device::Remote(1)),
      (35, Device::Remote(3)),
      (36, Device::Unknown(36)),
      (95, Device::Unknown(95)),
      (96, Device::Pump(1)),
      (111, Device::Pump(16)),
      (112, Device::Heater(1)),
      (127, Device::Heater(16)),
      (128, Device::Unknown(128)),
      (143, Device::Unknown(143)),
      (144, Device::IntelliChem(1)),
      (158, Device::IntelliChem(15)),
      (159, Device::Unknown(159)),
    ];
    for (addr, expected) in table {
      assert_eq!(Address(addr).device(), expected, "address {addr}");
    }
  }

  #[test]
  fn constants() {
    assert_eq!(Address::BROADCAST.device(), Device::Broadcast);
    assert_eq!(Address::CONTROLLER.device(), Device::Controller);
    assert_eq!(Address::DEFAULT_BRIDGE.device(), Device::Remote(1));
  }
}

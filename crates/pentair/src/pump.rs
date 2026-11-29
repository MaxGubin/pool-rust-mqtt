//! Pump status reply (action 7 from a pump). Read-only.

use crate::{
  address::Device,
  error::DecodeError,
  frame::{Frame, FrameKind, Header},
  message::Decode,
};

/// Pump status reply (A5, src 96..=111, action 7, 15-byte payload).
///
/// Read-only. The controller polls the pump, and we only listen in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PumpStatus {
  /// Byte 0: `0x0A` running, `0x04` stopped (raw kept for unknown values).
  pub command: u8,
  /// Byte 1.
  pub mode: u8,
  /// Byte 2.
  pub drive_state: u8,
  /// Bytes 3..=4, big-endian.
  pub watts: u16,
  /// Bytes 5..=6, big-endian.
  pub rpm: u16,
  /// Byte 7.
  pub flow_gpm: u8,
  /// Byte 8.
  pub ppc: u8,
  /// Byte 10.
  pub error: u8,
  /// Bytes 11..=12, big-endian.
  pub status_bits: u16,
  /// Bytes 13..=14: the pump's clock (hours, minutes), *not* time remaining.
  pub clock: (u8, u8),
}

impl PumpStatus {
  /// Whether the pump reports itself as running.
  pub fn is_running(&self) -> bool {
    self.command == 0x0A
  }
}

const PUMP_STATUS_LEN: usize = 15;

impl Decode for PumpStatus {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && matches!(header.src.device(), Device::Pump(_))
      && header.action == 7
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let p = &frame.payload;
    if p.len() < PUMP_STATUS_LEN {
      return Err(DecodeError::TooShort { need: PUMP_STATUS_LEN, got: p.len() });
    }
    Ok(PumpStatus {
      command: p[0],
      mode: p[1],
      drive_state: p[2],
      watts: u16::from_be_bytes([p[3], p[4]]),
      rpm: u16::from_be_bytes([p[5], p[6]]),
      flow_gpm: p[7],
      ppc: p[8],
      error: p[10],
      status_bits: u16::from_be_bytes([p[11], p[12]]),
      clock: (p[13], p[14]),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::address::Address;

  #[test]
  fn decode_reply() {
    let payload = [0x0A, 0, 2, 0x01, 0x40, 0x06, 0x0E, 45, 12, 0, 3, 0x00, 0x02, 14, 35];
    let f = Frame::a5(0, Address::CONTROLLER, Address(96), 7, &payload).unwrap();
    let s = PumpStatus::decode(&f).unwrap();
    assert!(s.is_running());
    assert_eq!(s.watts, 320);
    assert_eq!(s.rpm, 1550);
    assert_eq!(s.flow_gpm, 45);
    assert_eq!(s.ppc, 12);
    assert_eq!(s.error, 3);
    assert_eq!(s.status_bits, 2);
    assert_eq!(s.clock, (14, 35));
  }

  #[test]
  fn request_from_controller_does_not_match() {
    let f = Frame::a5(0, Address(96), Address::CONTROLLER, 7, &[]).unwrap();
    assert!(!PumpStatus::matches(&f.header));
  }

  #[test]
  fn short_reply() {
    let f = Frame::a5(0, Address::CONTROLLER, Address(97), 7, &[0; 4]).unwrap();
    assert!(PumpStatus::matches(&f.header));
    assert_eq!(PumpStatus::decode(&f), Err(DecodeError::TooShort { need: 15, got: 4 }));
  }
}

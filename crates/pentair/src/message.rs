//! Typed decoding of verified frames.
//!
//! When a frame reaches [`decode`], the [`crate::Framer`] has already verified its checksum: it is
//! a real frame from a real device, we may just not interpret it. Decoding is therefore
//! **infallible**; anything we don't interpret becomes [`Message::Other`] with a reason:
//!
//! | Case | Example | Result |
//! |---|---|---|
//! | Unknown device | src = 17 | `Other { reason: UnknownDevice }` |
//! | Known device, unknown action | controller action 109 | `Other { reason: UnknownAction }` |
//! | Known message, malformed payload | controller action 2 with 10 bytes | `Other { reason: Malformed(_) }` (deserves a warning) |

use crate::{
  address::{Address, Device},
  clock::{DateTime, GetDateTime, SetDateTime},
  command::SetCircuit,
  config::{CircuitConfig, CustomName, GetCircuitConfig, GetCustomName},
  error::DecodeError,
  frame::{Frame, FrameKind, Header},
  pump::PumpStatus,
  status::{CircuitId, ControllerStatus},
};

/// A decoded frame. Decoding is keyed by **(source device, action)** because the same action
/// number means different things for different devices (e.g. action 7 from a pump vs. the controller).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
  /// Action 2 from the controller, broadcast about every 2 s.
  ControllerStatus(ControllerStatus),
  /// Action 1 from any device: acknowledges `acked_action` sent by `to`.
  Ack(Ack),
  /// Action 134 sent to the controller by a remote (or by us, echoed back).
  SetCircuit {
    /// Sender of the command.
    from: Address,
    /// The command.
    cmd: SetCircuit,
  },
  /// Action 11 from the controller: a circuit's definition (reply to [`GetCircuitConfig`]).
  CircuitConfig(CircuitConfig),
  /// Action 10 from the controller: a custom circuit name (reply to [`GetCustomName`]).
  CustomName(CustomName),
  /// Action 203 sent to the controller by a remote (or by us, echoed back).
  GetCircuitConfig {
    /// Sender of the request.
    from: Address,
    /// The request.
    cmd: GetCircuitConfig,
  },
  /// Action 202 sent to the controller by a remote (or by us, echoed back).
  GetCustomName {
    /// Sender of the request.
    from: Address,
    /// The request.
    cmd: GetCustomName,
  },
  /// Action 5 from the controller: its date and time (reply to [`GetDateTime`]).
  DateTime(DateTime),
  /// Action 197 sent to the controller by a remote (or by us, echoed back).
  GetDateTime {
    /// Sender of the request.
    from: Address,
  },
  /// Action 133 sent to the controller by a remote (or by us, echoed back).
  SetDateTime {
    /// Sender of the command.
    from: Address,
    /// The command.
    cmd: SetDateTime,
  },
  /// Action 7 *from* a pump (15-byte payload). The controller's 0-byte request is `Other`.
  PumpStatus {
    /// Pump number 1..=16.
    pump: u8,
    /// Decoded status.
    status: PumpStatus,
  },
  /// A valid frame that we don't interpret, and why. Kept whole for logging and statistics.
  Other {
    /// The frame as received.
    frame: Frame,
    /// Why it wasn't decoded.
    reason: OtherReason,
  },
}

/// Why a verified frame was not decoded into a typed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherReason {
  /// The source address is outside every known device range ([`Device::Unknown`]).
  UnknownDevice,
  /// Known device, but no decoder for this action.
  UnknownAction,
  /// A decoder claimed the frame ([`Decode::matches`]) but rejected the payload.
  /// The only reason that deserves a warning.
  Malformed(DecodeError),
}

impl Message {
  /// True for `Other { reason: Malformed(_) }`.
  pub fn is_malformed(&self) -> bool {
    matches!(self, Message::Other { reason: OtherReason::Malformed(_), .. })
  }
}

/// Acknowledgement (action 1). The payload's first byte is the action being acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
  /// Device sending the acknowledgement.
  pub from: Address,
  /// Device whose command is acknowledged.
  pub to: Address,
  /// Action that was acknowledged.
  pub acked_action: u8,
}

/// Implemented by every message body type that can be parsed from a frame.
///
/// Implementors check `header.src`/`action` themselves via [`Decode::matches`], so [`decode`]
/// can stay a simple dispatch table and each type is unit-testable on its own.
pub trait Decode: Sized {
  /// True if this type is responsible for the frame (source device and action match).
  fn matches(header: &Header) -> bool;
  /// Parses the payload. Only called when `matches` returned true.
  fn decode(frame: &Frame) -> Result<Self, DecodeError>;
}

impl Decode for Ack {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5 && header.action == 1
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let Some(&acked_action) = frame.payload.first() else {
      return Err(DecodeError::TooShort { need: 1, got: 0 });
    };
    Ok(Ack { from: frame.header.src, to: frame.header.dst, acked_action })
  }
}

impl Decode for SetCircuit {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5 && header.action == 134 && header.dst == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    let p = &frame.payload;
    if p.len() < 2 {
      return Err(DecodeError::TooShort { need: 2, got: p.len() });
    }
    Ok(SetCircuit { circuit: CircuitId(p[0]), on: p[1] != 0 })
  }
}

/// Runs one decoder: `None` if it doesn't claim the frame.
fn try_decode<T: Decode>(frame: &Frame, wrap: impl FnOnce(T) -> Message) -> Option<Message> {
  if !T::matches(&frame.header) {
    return None;
  }
  Some(match T::decode(frame) {
    Ok(v) => wrap(v),
    Err(e) => Message::Other { frame: frame.clone(), reason: OtherReason::Malformed(e) },
  })
}

/// Decodes a verified frame into a [`Message`]. Infallible; see [`OtherReason`].
///
/// Dispatch order: classify `src` → if [`Device::Unknown`], `UnknownDevice`; otherwise try each
/// [`Decode`] type's `matches`; the first match decodes (success, or `Malformed`); no match → `UnknownAction`.
pub fn decode(frame: Frame) -> Message {
  if let Device::Unknown(_) = frame.source() {
    return Message::Other { frame, reason: OtherReason::UnknownDevice };
  }
  let src = frame.header.src;
  let decoded = try_decode::<ControllerStatus>(&frame, Message::ControllerStatus)
    .or_else(|| try_decode::<Ack>(&frame, Message::Ack))
    .or_else(|| try_decode::<SetCircuit>(&frame, |cmd| Message::SetCircuit { from: src, cmd }))
    .or_else(|| try_decode::<CircuitConfig>(&frame, Message::CircuitConfig))
    .or_else(|| try_decode::<CustomName>(&frame, Message::CustomName))
    .or_else(|| {
      try_decode::<GetCircuitConfig>(&frame, |cmd| Message::GetCircuitConfig { from: src, cmd })
    })
    .or_else(|| {
      try_decode::<GetCustomName>(&frame, |cmd| Message::GetCustomName { from: src, cmd })
    })
    .or_else(|| try_decode::<DateTime>(&frame, Message::DateTime))
    .or_else(|| try_decode::<GetDateTime>(&frame, |_| Message::GetDateTime { from: src }))
    .or_else(|| try_decode::<SetDateTime>(&frame, |cmd| Message::SetDateTime { from: src, cmd }))
    .or_else(|| {
      let pump = match src.device() {
        Device::Pump(n) => n,
        _ => 0,
      };
      try_decode::<PumpStatus>(&frame, |status| Message::PumpStatus { pump, status })
    });
  decoded.unwrap_or(Message::Other { frame, reason: OtherReason::UnknownAction })
}

/// One traffic pattern: who talks to whom with which action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrafficKey {
  /// Framing.
  pub kind: FrameKind,
  /// Sender.
  pub src: Address,
  /// Receiver.
  pub dst: Address,
  /// Action byte.
  pub action: u8,
}

impl From<&Header> for TrafficKey {
  fn from(h: &Header) -> Self {
    TrafficKey { kind: h.kind, src: h.src, dst: h.dst, action: h.action }
  }
}

/// Counts of everything [`decode`] produced, plus a small table of distinct traffic patterns.
/// Used by the sniffer's `--stats` and published by the firmware to `pool/diag`.
#[derive(Clone, Debug, Default)]
pub struct TrafficStats {
  /// Frames decoded into a typed message.
  pub decoded: u32,
  /// `Other { UnknownDevice }`.
  pub unknown_device: u32,
  /// `Other { UnknownAction }`.
  pub unknown_action: u32,
  /// `Other { Malformed(_) }`.
  pub malformed: u32,
  /// Frames seen per distinct pattern. Holds at most 32 entries; once full, frames of new
  /// patterns are only counted in `patterns_overflow`.
  pub patterns: heapless::FnvIndexMap<TrafficKey, u32, 32>,
  /// Frames whose pattern didn't fit in `patterns`.
  pub patterns_overflow: u32,
}

impl TrafficStats {
  /// Records one decoded message. `header` is the frame's header, copied before decoding
  /// (`Header` is `Copy`; typed message variants don't carry it). Returns `true` if the pattern
  /// was seen **for the first time**, so the caller can log new patterns once instead of every frame.
  pub fn record(&mut self, header: &Header, msg: &Message) -> bool {
    match msg {
      Message::Other { reason: OtherReason::UnknownDevice, .. } => self.unknown_device += 1,
      Message::Other { reason: OtherReason::UnknownAction, .. } => self.unknown_action += 1,
      Message::Other { reason: OtherReason::Malformed(_), .. } => self.malformed += 1,
      _ => self.decoded += 1,
    }
    let key = TrafficKey::from(header);
    if let Some(count) = self.patterns.get_mut(&key) {
      *count += 1;
      return false;
    }
    match self.patterns.insert(key, 1) {
      Ok(_) => true,
      Err(_) => {
        self.patterns_overflow += 1;
        false
      }
    }
  }

  /// Returns the current counters and resets them (for periodic reporting).
  pub fn take(&mut self) -> TrafficStats {
    core::mem::take(self)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn unknown_device() {
    let f = Frame::a5(1, Address::CONTROLLER, Address(17), 1, &[109]).unwrap();
    assert!(matches!(decode(f), Message::Other { reason: OtherReason::UnknownDevice, .. }));
  }

  #[test]
  fn unknown_action() {
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 109, &[0; 10]).unwrap();
    assert!(matches!(decode(f), Message::Other { reason: OtherReason::UnknownAction, .. }));
  }

  #[test]
  fn malformed_status() {
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &[0; 10]).unwrap();
    let m = decode(f);
    assert!(m.is_malformed());
    assert!(matches!(
      m,
      Message::Other {
        reason: OtherReason::Malformed(DecodeError::TooShort { need: 23, got: 10 }),
        ..
      }
    ));
  }

  #[test]
  fn ack() {
    let f = Frame::a5(1, Address::DEFAULT_BRIDGE, Address::CONTROLLER, 1, &[134]).unwrap();
    assert_eq!(
      decode(f),
      Message::Ack(Ack {
        from: Address::CONTROLLER,
        to: Address::DEFAULT_BRIDGE,
        acked_action: 134
      })
    );
  }

  #[test]
  fn set_circuit_from_remote() {
    let f = Frame::a5(1, Address::CONTROLLER, Address(32), 134, &[2, 1]).unwrap();
    assert_eq!(
      decode(f),
      Message::SetCircuit {
        from: Address(32),
        cmd: SetCircuit { circuit: CircuitId(2), on: true }
      }
    );
  }

  #[test]
  fn pump_status_number() {
    let f = Frame::a5(0, Address::CONTROLLER, Address(97), 7, &[0; 15]).unwrap();
    assert!(matches!(decode(f), Message::PumpStatus { pump: 2, .. }));
  }

  fn header(src: u8, action: u8) -> Header {
    Header { kind: FrameKind::A5, sub: 1, dst: Address::BROADCAST, src: Address(src), action }
  }

  #[test]
  fn record_first_seen_only_once() {
    let mut s = TrafficStats::default();
    let h = header(16, 109);
    let m = decode(Frame::a5(1, h.dst, h.src, h.action, &[]).unwrap());
    assert!(s.record(&h, &m));
    assert!(!s.record(&h, &m));
    assert_eq!(s.patterns.get(&TrafficKey::from(&h)), Some(&2));
    assert_eq!(s.unknown_action, 2);
  }

  #[test]
  fn record_overflow_after_32_patterns() {
    let mut s = TrafficStats::default();
    let m = Message::Ack(Ack { from: Address(16), to: Address(15), acked_action: 0 });
    for action in 0..32u8 {
      assert!(s.record(&header(16, action), &m));
    }
    assert!(!s.record(&header(16, 200), &m));
    assert!(!s.record(&header(16, 201), &m));
    assert_eq!(s.patterns.len(), 32);
    assert_eq!(s.patterns_overflow, 2);
    let taken = s.take();
    assert_eq!(taken.decoded, 34);
    assert_eq!(s.decoded, 0);
    assert!(s.patterns.is_empty());
  }
}

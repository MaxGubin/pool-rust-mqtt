//! Frames, headers, checksums and encoding. The only place that knows the wire format.

use core::fmt;

use crate::{
  address::{Address, Device},
  error::FrameError,
};

/// Maximum payload length of an A5 frame. Longer LEN bytes indicate a collision.
pub const MAX_A5_PAYLOAD: usize = 75;
/// Maximum payload length of a chlorinator frame before it's treated as a runaway.
pub const MAX_CHLOR_PAYLOAD: usize = 25;
/// The preamble sent before every A5 frame.
pub const A5_PREAMBLE: [u8; 3] = [0xFF, 0x00, 0xFF];
/// The byte that starts the A5 header (and is the first byte covered by the checksum).
pub const A5_START: u8 = 0xA5;
/// Chlorinator frame start (`DLE STX`).
pub const CHLOR_START: [u8; 2] = [0x10, 0x02];
/// Chlorinator frame end (`DLE ETX`).
pub const CHLOR_END: [u8; 2] = [0x10, 0x03];
/// Address used as `src` for frames sent *by* the chlorinator, which carry no source byte.
pub const CHLORINATOR_ADDR: Address = Address(0x50);

/// Bytes of an A5 frame around the payload: preamble 3 + header 6 + checksum 2.
const A5_OVERHEAD: usize = 11;
/// Bytes of a chlorinator frame around the payload: `10 02 DST ACT` + `CHK 10 03`.
const CHLOR_OVERHEAD: usize = 7;

/// Fixed-capacity frame payload.
pub type Payload = heapless::Vec<u8, MAX_A5_PAYLOAD>;

/// Which framing a frame used on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameKind {
  /// `FF 00 FF A5 SUB DST SRC ACT LEN payload CHK_HI CHK_LO`
  A5,
  /// `10 02 DST ACT payload CHK 10 03` (IntelliChlor). No SRC or SUB byte.
  Chlorinator,
}

/// The routing part of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
  /// Which framing the frame used.
  pub kind: FrameKind,
  /// Header byte 1 of A5 frames. 0x00 for pump, chem and heater traffic. Controller traffic
  /// uses a panel-specific value (0x01 on this bus); see [`crate::link::Link`] for how it's learned.
  /// Always 0 for chlorinator frames.
  pub sub: u8,
  /// Destination address.
  pub dst: Address,
  /// For chlorinator frames this is synthesized: [`Address::CONTROLLER`] if `dst` is the
  /// chlorinator (0x50..=0x5F), otherwise the chlorinator itself ([`CHLORINATOR_ADDR`]).
  pub src: Address,
  /// Action (command) byte.
  pub action: u8,
}

/// A complete, checksum-verified frame.
///
/// Invariant: `payload.len() <= MAX_A5_PAYLOAD` (or `MAX_CHLOR_PAYLOAD` for chlorinator frames).
///
/// Not `Copy`: it carries a 75-byte buffer, so copies should be explicit (`.clone()`).
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
  /// Routing information.
  pub header: Header,
  /// Payload bytes (excluding checksum and terminator).
  pub payload: Payload,
}

/// Hand-written so logs are readable and match the hex in captures and njsPC packet logs:
///
/// ```text
/// A5 sub=01 16→15 act=2 len=29 [0C 1E 20 00 00 00 00 00 00 00 …]
/// CHLOR 16→80 act=17 len=1 [0A]
/// ```
impl fmt::Debug for Frame {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let h = &self.header;
    match h.kind {
      FrameKind::A5 => write!(f, "A5 sub={:02X} ", h.sub)?,
      FrameKind::Chlorinator => write!(f, "CHLOR ")?,
    }
    write!(f, "{}→{} act={} len={} [", h.src.0, h.dst.0, h.action, self.payload.len())?;
    for (i, b) in self.payload.iter().enumerate() {
      if i > 0 {
        f.write_str(" ")?;
      }
      write!(f, "{b:02X}")?;
    }
    f.write_str("]")
  }
}

impl Frame {
  /// Builds an A5 frame. Fails with [`FrameError::PayloadTooLong`] above 75 bytes.
  pub fn a5(
    sub: u8,
    dst: Address,
    src: Address,
    action: u8,
    payload: &[u8],
  ) -> Result<Self, FrameError> {
    let payload = Payload::from_slice(payload).map_err(|_| FrameError::PayloadTooLong)?;
    Ok(Frame { header: Header { kind: FrameKind::A5, sub, dst, src, action }, payload })
  }

  /// Serializes the frame, including preamble and checksum, into `out`.
  /// Returns the number of bytes written. `out` must hold at least [`Frame::wire_len`] bytes.
  pub fn encode(&self, out: &mut [u8]) -> Result<usize, FrameError> {
    let need = self.wire_len();
    if out.len() < need {
      return Err(FrameError::BufferTooSmall { need });
    }
    let h = &self.header;
    let n = self.payload.len();
    match h.kind {
      FrameKind::A5 => {
        if n > MAX_A5_PAYLOAD {
          return Err(FrameError::PayloadTooLong);
        }
        out[..3].copy_from_slice(&A5_PREAMBLE);
        out[3..9].copy_from_slice(&[A5_START, h.sub, h.dst.0, h.src.0, h.action, n as u8]);
        out[9..9 + n].copy_from_slice(&self.payload);
        let chk = a5_checksum(&out[3..9 + n]);
        out[9 + n..11 + n].copy_from_slice(&chk.to_be_bytes());
      }
      FrameKind::Chlorinator => {
        if n > MAX_CHLOR_PAYLOAD {
          return Err(FrameError::PayloadTooLong);
        }
        out[..4].copy_from_slice(&[CHLOR_START[0], CHLOR_START[1], h.dst.0, h.action]);
        out[4..4 + n].copy_from_slice(&self.payload);
        out[4 + n] = chlor_checksum(&out[..4 + n]);
        out[5 + n..7 + n].copy_from_slice(&CHLOR_END);
      }
    }
    Ok(need)
  }

  /// Exact number of bytes [`Frame::encode`] writes.
  pub fn wire_len(&self) -> usize {
    self.payload.len()
      + match self.header.kind {
        FrameKind::A5 => A5_OVERHEAD,
        FrameKind::Chlorinator => CHLOR_OVERHEAD,
      }
  }

  /// The device that sent this frame. Shorthand for `self.header.src.device()`.
  pub fn source(&self) -> Device {
    self.header.src.device()
  }
}

/// 16-bit checksum of an A5 frame: sum of every byte from `A5` through the last payload byte.
/// `bytes` must start at the `A5` byte.
pub fn a5_checksum(bytes: &[u8]) -> u16 {
  bytes.iter().fold(0u16, |sum, &b| sum.wrapping_add(b as u16))
}

/// 8-bit chlorinator checksum: sum of `10 02 DST ACT payload` modulo 256.
pub fn chlor_checksum(bytes: &[u8]) -> u8 {
  bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn checksum_of_known_pool_log_frame() {
    // pool.log: "Processing packet [0, 96, 16, 4, 1, 255]" (controller → pump 1, remote control).
    // A5 + 0 + 96 + 16 + 4 + 1 + 255 = 537 = 0x0219.
    assert_eq!(a5_checksum(&[0xA5, 0, 96, 16, 4, 1, 255]), 0x0219);
  }

  #[test]
  fn encode_a5() {
    let f = Frame::a5(0x01, Address::CONTROLLER, Address::DEFAULT_BRIDGE, 134, &[2, 1]).unwrap();
    let mut out = [0u8; 32];
    let n = f.encode(&mut out).unwrap();
    assert_eq!(n, f.wire_len());
    // A5 01 10 21 86 02 02 01 → sum = 165+1+16+33+134+2+2+1 = 354 = 0x0162
    assert_eq!(
      &out[..n],
      &[0xFF, 0x00, 0xFF, 0xA5, 0x01, 0x10, 0x21, 0x86, 0x02, 0x02, 0x01, 0x01, 0x62]
    );
  }

  #[test]
  fn encode_chlorinator() {
    // njsPC example: 10 02 50 11 00 [73] 10 03 (16+2+80+17+0 = 115 = 0x73).
    let f = Frame {
      header: Header {
        kind: FrameKind::Chlorinator,
        sub: 0,
        dst: Address(0x50),
        src: Address::CONTROLLER,
        action: 0x11,
      },
      payload: Payload::from_slice(&[0]).unwrap(),
    };
    let mut out = [0u8; 16];
    let n = f.encode(&mut out).unwrap();
    assert_eq!(&out[..n], &[0x10, 0x02, 0x50, 0x11, 0x00, 0x73, 0x10, 0x03]);
  }

  #[test]
  fn payload_too_long_rejected() {
    let long = [0u8; 76];
    assert_eq!(
      Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &long),
      Err(FrameError::PayloadTooLong)
    );
    assert!(Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &long[..75]).is_ok());
  }

  #[test]
  fn buffer_too_small() {
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &[1, 2, 3]).unwrap();
    let mut out = [0u8; 10];
    assert_eq!(f.encode(&mut out), Err(FrameError::BufferTooSmall { need: 14 }));
  }

  #[test]
  fn debug_format() {
    use std::format;
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &[0x0C, 0x1E]).unwrap();
    assert_eq!(format!("{f:?}"), "A5 sub=01 16→15 act=2 len=2 [0C 1E]");
  }
}

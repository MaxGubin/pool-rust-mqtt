//! Byte stream → verified frames.
//!
//! The UART delivers arbitrary chunks: a whole frame, part of one, or several frames with the last
//! one unfinished. [`Framer::feed`] copies bytes in; [`Framer::next_frame`] hands results out:
//!
//! | `next_frame()` returns | Meaning |
//! |---|---|
//! | `Some(Ok(frame))` | A complete frame with a valid checksum |
//! | `Some(Err(e))` | Bytes that looked like a frame but weren't. Already resynchronised |
//! | `None` | Need more bytes. An unfinished frame (if any) stays buffered |
//!
//! State machine:
//!
//! ```text
//! Hunt ──FF 00 FF A5──▶ A5Header(6) ──LEN≤75──▶ A5Payload(LEN) ──▶ A5Checksum(2) ──ok──▶ emit, Hunt
//!   │                        │ LEN>75                                   │ bad
//!   │                        └──────── overlength, rewind ◀────────────┘ bad_checksum, rewind
//!   └──10 02 (00|50..5F)──▶ ChlorPayload ──…CHK 10 03──▶ verify ──▶ emit / bad_checksum, rewind
//!                                │ >25 bytes
//!                                └── runaway, rewind
//! ```
//!
//! "Rewind" re-scans the buffered bytes starting one byte after the frame's start, so a real frame
//! that began inside a corrupted one is not lost (same as nodejs-poolController).
//!
//! Implementation: the buffer always starts at the current frame candidate (or at unexamined
//! bytes), and each `next_frame` call re-parses from the start of the buffer. Frames are at most
//! 86 bytes, so re-parsing a partial frame after each `feed` is cheap and keeps the code stateless.

use crate::{
  address::Address,
  error::FrameError,
  frame::{
    A5_PREAMBLE, A5_START, CHLOR_END, CHLOR_START, CHLORINATOR_ADDR, Frame, FrameKind, Header,
    MAX_A5_PAYLOAD, MAX_CHLOR_PAYLOAD, Payload, a5_checksum, chlor_checksum,
  },
  trace,
};

/// Preamble + `A5` + SUB DST SRC ACT LEN.
const A5_HEADER_LEN: usize = 9;
/// `10 02 DST ACT`.
const CHLOR_HEADER_LEN: usize = 4;

/// Counters for diagnostics (published to MQTT as `pool/diag`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FramerStats {
  /// Frames emitted with a valid checksum.
  pub frames_ok: u32,
  /// Frames rejected because of a checksum mismatch.
  pub bad_checksum: u32,
  /// A5 frames whose LEN byte was > 75.
  pub overlength: u32,
  /// Chlorinator frames with no `10 03` within 25 bytes.
  pub runaway: u32,
  /// Bytes outside any frame: line noise, unidentified `FF 00 FF xx`, partial frames.
  pub bytes_skipped: u32,
}

impl FramerStats {
  /// Returns the current counters and resets them to zero (for periodic reporting).
  pub fn take(&mut self) -> FramerStats {
    core::mem::take(self)
  }
}

/// Incremental parser that turns raw UART bytes into verified [`Frame`]s.
///
/// - Accepts input in chunks of any size, including one byte at a time and frames split
///   across chunks.
/// - Recognises both A5 and chlorinator framing.
/// - **Resynchronises after errors:** on a bad checksum or an over-long LEN, it resumes
///   searching at the byte *after* the frame's start marker. A real frame that started inside
///   the corrupted one is therefore not lost.
/// - Never allocates. `N` is the internal buffer size; `N >= 150` is checked at compile time.
///
/// ```
/// # use pentair::Framer;
/// # let uart_bytes = [0u8; 10];
/// # fn handle(_: pentair::Frame) {}
/// let mut framer: Framer = Framer::new();
/// let mut rest = &uart_bytes[..];
/// while !rest.is_empty() {
///     let used = framer.feed(rest);
///     rest = &rest[used..];
///     while let Some(result) = framer.next_frame() {      // drain until "need more bytes"
///         match result {
///             Ok(frame) => handle(frame),
///             Err(e) => { /* also counted in framer.stats() */ let _ = e; }
///         }
///     }
/// }
/// ```
pub struct Framer<const N: usize = 256> {
  buf: heapless::Vec<u8, N>,
  stats: FramerStats,
}

impl<const N: usize> Default for Framer<N> {
  fn default() -> Self {
    Self::new()
  }
}

/// Result of looking for a frame start at some position.
enum Start {
  A5,
  Chlorinator,
  /// The bytes so far are a prefix of a start marker.
  NeedMore,
  NoMatch,
}

/// Result of parsing a frame that starts at buffer offset 0.
enum Parsed {
  Done(Result<Frame, FrameError>),
  NeedMore,
}

impl<const N: usize> Framer<N> {
  /// Creates an empty framer.
  pub const fn new() -> Self {
    const { assert!(N >= 150, "Framer buffer must be at least 150 bytes (85 kept + 64 read)") };
    Framer {
      buf: heapless::Vec::new(),
      stats: FramerStats {
        frames_ok: 0,
        bad_checksum: 0,
        overlength: 0,
        runaway: 0,
        bytes_skipped: 0,
      },
    }
  }

  /// Copies as many bytes as fit into the internal buffer and returns how many were accepted.
  /// Returns less than `bytes.len()` only if results haven't been drained with
  /// [`Framer::next_frame`]; after draining, at least `N - 85` bytes are free.
  pub fn feed(&mut self, bytes: &[u8]) -> usize {
    let take = (N - self.buf.len()).min(bytes.len());
    // Cannot fail: `take` fits in the remaining capacity.
    let _ = self.buf.extend_from_slice(&bytes[..take]);
    take
  }

  /// Processes buffered bytes and returns the next result, or `None` when more bytes are needed.
  /// A partial frame stays buffered across calls.
  pub fn next_frame(&mut self) -> Option<Result<Frame, FrameError>> {
    // Hunt: find the first position that is (or may become) a frame start.
    let mut found = None;
    for i in 0..self.buf.len() {
      match classify(&self.buf[i..]) {
        Start::NoMatch => continue,
        start => {
          found = Some((i, start));
          break;
        }
      }
    }
    let Some((i, start)) = found else {
      // Nothing that could start a frame: everything buffered is noise.
      self.skip(self.buf.len());
      return None;
    };
    self.skip(i);
    let parsed = match start {
      Start::A5 => self.parse_a5(),
      Start::Chlorinator => self.parse_chlorinator(),
      Start::NeedMore | Start::NoMatch => Parsed::NeedMore,
    };
    match parsed {
      Parsed::Done(result) => Some(result),
      Parsed::NeedMore => None,
    }
  }

  /// Discards buffered bytes and any partial frame. For example, call it after a long idle gap.
  pub fn reset(&mut self) {
    self.buf.clear();
  }

  /// Cumulative counters since creation (or since [`FramerStats::take`]).
  pub fn stats(&self) -> &FramerStats {
    &self.stats
  }

  /// Mutable access to the counters, e.g. for [`FramerStats::take`].
  pub fn stats_mut(&mut self) -> &mut FramerStats {
    &mut self.stats
  }

  /// Parses an A5 frame starting at buffer offset 0 (the `FF` of the preamble).
  fn parse_a5(&mut self) -> Parsed {
    if self.buf.len() < A5_HEADER_LEN {
      return Parsed::NeedMore;
    }
    let len = self.buf[8];
    if len as usize > MAX_A5_PAYLOAD {
      self.stats.overlength += 1;
      trace!("framer: overlength A5 frame (len {len}), rewinding");
      self.rewind();
      return Parsed::Done(Err(FrameError::Overlength { len }));
    }
    let len = len as usize;
    let payload_end = A5_HEADER_LEN + len;
    let total = payload_end + 2;
    if self.buf.len() < total {
      return Parsed::NeedMore;
    }
    let expected = a5_checksum(&self.buf[3..payload_end]);
    let got = u16::from_be_bytes([self.buf[payload_end], self.buf[payload_end + 1]]);
    if expected != got {
      self.stats.bad_checksum += 1;
      trace!("framer: A5 checksum mismatch ({expected:#06x} vs {got:#06x}), rewinding");
      self.rewind();
      return Parsed::Done(Err(FrameError::BadChecksum { expected, got }));
    }
    let b = &self.buf;
    let frame = Frame {
      header: Header {
        kind: FrameKind::A5,
        sub: b[4],
        dst: Address(b[5]),
        src: Address(b[6]),
        action: b[7],
      },
      // Cannot fail: len <= MAX_A5_PAYLOAD.
      payload: Payload::from_slice(&b[A5_HEADER_LEN..payload_end]).unwrap_or_default(),
    };
    self.consume(total);
    self.stats.frames_ok += 1;
    Parsed::Done(Ok(frame))
  }

  /// Parses a chlorinator frame starting at buffer offset 0 (`10 02 DST`, already validated).
  fn parse_chlorinator(&mut self) -> Parsed {
    if self.buf.len() < CHLOR_HEADER_LEN {
      return Parsed::NeedMore;
    }
    // Find `CHK 10 03`: `i` is the offset of the checksum byte.
    let mut i = CHLOR_HEADER_LEN;
    loop {
      if i - CHLOR_HEADER_LEN > MAX_CHLOR_PAYLOAD {
        self.stats.runaway += 1;
        trace!("framer: chlorinator frame without terminator, rewinding");
        self.rewind();
        return Parsed::Done(Err(FrameError::Runaway));
      }
      if i + 2 >= self.buf.len() {
        return Parsed::NeedMore;
      }
      if self.buf[i + 1..i + 3] == CHLOR_END {
        break;
      }
      i += 1;
    }
    let expected = chlor_checksum(&self.buf[..i]);
    let got = self.buf[i];
    if expected != got {
      self.stats.bad_checksum += 1;
      trace!("framer: chlorinator checksum mismatch, rewinding");
      self.rewind();
      return Parsed::Done(Err(FrameError::BadChecksum {
        expected: expected as u16,
        got: got as u16,
      }));
    }
    let b = &self.buf;
    let dst = Address(b[2]);
    let src = if is_chlorinator_addr(b[2]) { Address::CONTROLLER } else { CHLORINATOR_ADDR };
    let frame = Frame {
      header: Header { kind: FrameKind::Chlorinator, sub: 0, dst, src, action: b[3] },
      // Cannot fail: payload <= MAX_CHLOR_PAYLOAD < MAX_A5_PAYLOAD.
      payload: Payload::from_slice(&b[CHLOR_HEADER_LEN..i]).unwrap_or_default(),
    };
    self.consume(i + 3);
    self.stats.frames_ok += 1;
    Parsed::Done(Ok(frame))
  }

  /// Drops the first byte of a rejected frame so the hunt restarts one byte after its start.
  fn rewind(&mut self) {
    self.skip(1);
  }

  /// Removes `n` leading bytes and counts them as skipped.
  fn skip(&mut self, n: usize) {
    self.stats.bytes_skipped += n as u32;
    self.consume(n);
  }

  /// Removes `n` leading bytes.
  fn consume(&mut self, n: usize) {
    let len = self.buf.len();
    self.buf.copy_within(n..len, 0);
    self.buf.truncate(len - n);
  }
}

fn is_chlorinator_addr(b: u8) -> bool {
  (0x50..=0x5F).contains(&b)
}

/// Checks whether `b` starts with a frame start marker.
fn classify(b: &[u8]) -> Start {
  match b[0] {
    0xFF => {
      let marker = [A5_PREAMBLE[0], A5_PREAMBLE[1], A5_PREAMBLE[2], A5_START];
      let k = b.len().min(marker.len());
      if b[..k] != marker[..k] {
        Start::NoMatch
      } else if k < marker.len() {
        Start::NeedMore
      } else {
        Start::A5
      }
    }
    0x10 => {
      if b.len() < 2 {
        Start::NeedMore
      } else if b[1] != CHLOR_START[1] {
        Start::NoMatch
      } else if b.len() < 3 {
        Start::NeedMore
      } else if b[2] == 0x00 || is_chlorinator_addr(b[2]) {
        Start::Chlorinator
      } else {
        Start::NoMatch
      }
    }
    _ => Start::NoMatch,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn a5(payload: &[u8]) -> ([u8; 96], usize) {
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, payload).unwrap();
    let mut out = [0u8; 96];
    let n = f.encode(&mut out).unwrap();
    (out, n)
  }

  #[test]
  fn need_more_then_frame() {
    let (bytes, n) = a5(&[1, 2, 3, 4, 5]);
    let mut fr: Framer = Framer::new();
    assert_eq!(fr.feed(&bytes[..n / 2]), n / 2);
    assert!(fr.next_frame().is_none());
    fr.feed(&bytes[n / 2..n]);
    let frame = fr.next_frame().unwrap().unwrap();
    assert_eq!(&frame.payload[..], &[1, 2, 3, 4, 5]);
    assert!(fr.next_frame().is_none());
    assert_eq!(fr.stats().frames_ok, 1);
    assert_eq!(fr.stats().bytes_skipped, 0);
  }

  #[test]
  fn hunt_keeps_partial_marker() {
    let mut fr: Framer = Framer::new();
    fr.feed(&[0x00, 0x42, 0xFF, 0x00]);
    assert!(fr.next_frame().is_none());
    assert_eq!(fr.stats().bytes_skipped, 2);
    assert_eq!(fr.buf.len(), 2);
  }

  #[test]
  fn unidentified_preamble_is_skipped() {
    let (bytes, n) = a5(&[7]);
    let mut fr: Framer = Framer::new();
    fr.feed(&[0xFF, 0x00, 0xFF, 0x42]);
    fr.feed(&bytes[..n]);
    assert_eq!(&fr.next_frame().unwrap().unwrap().payload[..], &[7]);
  }

  #[test]
  fn chlorinator_frame() {
    let mut fr: Framer = Framer::new();
    fr.feed(&[0x10, 0x02, 0x50, 0x11, 0x00, 0x73, 0x10, 0x03]);
    let f = fr.next_frame().unwrap().unwrap();
    assert_eq!(f.header.kind, FrameKind::Chlorinator);
    assert_eq!(f.header.src, Address::CONTROLLER);
    assert_eq!(f.header.dst, Address(0x50));
    assert_eq!(f.header.action, 0x11);
    assert_eq!(&f.payload[..], &[0x00]);
  }

  #[test]
  fn chlorinator_reply_src_is_chlorinator() {
    // 10 02 00 12 [payload 2 bytes] chk 10 03
    let body = [0x10, 0x02, 0x00, 0x12, 0x4B, 0x80];
    let chk = chlor_checksum(&body);
    let mut fr: Framer = Framer::new();
    fr.feed(&body);
    fr.feed(&[chk, 0x10, 0x03]);
    let f = fr.next_frame().unwrap().unwrap();
    assert_eq!(f.header.src, CHLORINATOR_ADDR);
    assert_eq!(f.header.dst, Address(0));
  }

  #[test]
  fn chlorinator_runaway() {
    let mut fr: Framer = Framer::new();
    fr.feed(&[0x10, 0x02, 0x50, 0x11]);
    fr.feed(&[0x55; 40]);
    assert_eq!(fr.next_frame(), Some(Err(FrameError::Runaway)));
    assert_eq!(fr.stats().runaway, 1);
  }

  #[test]
  fn stats_take_resets() {
    let mut fr: Framer = Framer::new();
    fr.feed(&[1, 2, 3]);
    assert!(fr.next_frame().is_none());
    let s = fr.stats_mut().take();
    assert_eq!(s.bytes_skipped, 3);
    assert_eq!(fr.stats().bytes_skipped, 0);
  }
}

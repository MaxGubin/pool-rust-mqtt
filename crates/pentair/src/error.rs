//! Error types.

use core::fmt;

/// Framing and encoding errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
  /// The received checksum didn't match the computed one.
  BadChecksum {
    /// Checksum computed from the received bytes.
    expected: u16,
    /// Checksum carried by the frame.
    got: u16,
  },
  /// An A5 frame's LEN byte exceeded [`crate::frame::MAX_A5_PAYLOAD`] (a collision or garbage).
  Overlength {
    /// The LEN byte as received.
    len: u8,
  },
  /// A chlorinator frame had no `10 03` terminator within
  /// [`crate::frame::MAX_CHLOR_PAYLOAD`] payload bytes.
  Runaway,
  /// A payload longer than the frame kind allows was passed to a constructor.
  PayloadTooLong,
  /// The output buffer passed to [`crate::Frame::encode`] is too small.
  BufferTooSmall {
    /// Bytes required.
    need: usize,
  },
}

/// Returned by [`crate::Decode::decode`]. Never surfaces as an `Err` from [`crate::decode`];
/// it ends up in [`crate::OtherReason::Malformed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
  /// The payload is shorter than the message requires.
  TooShort {
    /// Minimum payload length.
    need: usize,
    /// Actual payload length.
    got: usize,
  },
  /// A payload byte has a value the decoder can't accept.
  InvalidValue {
    /// Payload offset.
    byte: usize,
    /// The offending value.
    value: u8,
  },
}

/// Errors from [`crate::Link`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
  /// The outbound queue already holds its maximum number of pending commands.
  QueueFull,
}

impl fmt::Display for FrameError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      FrameError::BadChecksum { expected, got } => {
        write!(f, "bad checksum: computed {expected:#06x}, frame has {got:#06x}")
      }
      FrameError::Overlength { len } => write!(f, "frame length {len} exceeds 75 bytes"),
      FrameError::Runaway => write!(f, "chlorinator frame without terminator"),
      FrameError::PayloadTooLong => write!(f, "payload too long"),
      FrameError::BufferTooSmall { need } => {
        write!(f, "output buffer too small, need {need} bytes")
      }
    }
  }
}

impl fmt::Display for DecodeError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      DecodeError::TooShort { need, got } => {
        write!(f, "payload too short: need {need} bytes, got {got}")
      }
      DecodeError::InvalidValue { byte, value } => {
        write!(f, "invalid value {value:#04x} at payload byte {byte}")
      }
    }
  }
}

impl fmt::Display for LinkError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      LinkError::QueueFull => write!(f, "outbound command queue is full"),
    }
  }
}

#[cfg(feature = "std")]
impl std::error::Error for FrameError {}
#[cfg(feature = "std")]
impl std::error::Error for DecodeError {}
#[cfg(feature = "std")]
impl std::error::Error for LinkError {}

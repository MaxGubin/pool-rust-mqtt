//! Pentair RS-485 protocol support for EasyTouch / IntelliTouch / SunTouch panels.
//!
//! The crate is a stack of pure, I/O-free layers:
//!
//! ```text
//! UART bytes ─▶ Framer ─▶ Frame ─▶ decode ─▶ Message ─┬─▶ application (state, MQTT, …)
//!                                                     └─▶ Link (ACK matching, retries)
//!                     UART ◀── Frame::encode ◀── Link ◀── Command (SetCircuit, …)
//! ```
//!
//! [`driver::Driver`] glues the layers to a [`driver::Transport`] and a [`driver::Clock`], so
//! the same code runs in unit tests, the `pentair-sniff` host tool and the ESP32 firmware.
//!
//! Design notes:
//! - `no_std` and no `alloc`: every buffer has a fixed capacity (payloads are ≤ 75 bytes).
//! - No hidden time: callers pass a monotonic millisecond counter.
//! - Unknown traffic is data, not an error: it decodes to [`Message::Other`] with an
//!   [`OtherReason`].
//!
//! See `docs/pentair-crate-design.md` for the full design.
//!
//! The whole working system that uses an ESP32-C6 microcontroller and Home Assistant as the UI is at <https://github.com/MaxGubin/pool-rust-mqtt>.

#![cfg_attr(not(feature = "std"), no_std)]
#![warn(missing_docs)]

#[cfg(test)]
extern crate std;

pub mod address;
pub mod clock;
pub mod command;
pub mod config;
pub mod driver;
pub mod error;
pub mod frame;
pub mod framer;
pub mod link;
pub mod message;
pub mod pump;
pub mod status;

pub use address::{Address, Device};
pub use clock::{DateTime, GetDateTime, SetDateTime};
pub use command::{AnyCommand, Command, SetCircuit};
pub use config::{
  CircuitConfig, CircuitFunction, CircuitName, CustomName, GetCircuitConfig, GetCustomName,
  builtin_circuit_name, name_suggests_light,
};
pub use driver::{Clock, Driver, Event, Transport};
pub use error::{DecodeError, FrameError, LinkError};
pub use frame::{Frame, FrameKind, Header, Payload};
pub use framer::{Framer, FramerStats};
pub use link::{Link, LinkAction, LinkConfig, LinkStats, TxId, TxOutcome};
pub use message::{Ack, Decode, Message, OtherReason, TrafficKey, TrafficStats, decode};
pub use pump::PumpStatus;
pub use status::{
  CircuitId, CircuitSet, ControllerStatus, HeatStatus, PanelMode, TempUnits, Temperature,
};

/// Trace logging that compiles to nothing without the `log` feature.
macro_rules! trace {
    ($($arg:tt)*) => {
        #[cfg(feature = "log")]
        log::trace!($($arg)*);
    };
}
pub(crate) use trace;

// Compiles and runs the README examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

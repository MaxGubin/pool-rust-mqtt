//! Glue for real I/O: runs Framer + decode + Link over a [`Transport`].

use crate::{
  command::AnyCommand,
  error::{FrameError, LinkError},
  frame::Frame,
  framer::{Framer, FramerStats},
  link::{Link, LinkAction, LinkConfig, LinkStats, TxId, TxOutcome},
  message::{Message, TrafficStats, decode},
};

/// Bytes read from the transport per `step`.
const RX_CHUNK: usize = 64;
/// Upper bound for the read timeout in one `step`.
const MAX_READ_WAIT_MS: u32 = 20;
/// Timeout passed to [`Transport::flush`].
const FLUSH_TIMEOUT_MS: u32 = 200;
/// Largest A5 frame on the wire.
const MAX_WIRE: usize = crate::frame::MAX_A5_PAYLOAD + 11;

/// Minimal blocking byte transport. Implemented for the ESP UART (firmware), a Linux serial port
/// (`pentair-sniff`) and an in-memory simulated bus (tests).
pub trait Transport {
  /// Transport-specific error.
  type Error: core::fmt::Debug;

  /// Reads whatever is available, waiting up to `timeout_ms`. `Ok(0)` means nothing arrived;
  /// a timeout is never an error.
  fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, Self::Error>;

  /// Queues all bytes for transmission and returns once they're in the TX buffer or FIFO.
  /// It does **not** wait for them to be sent.
  ///
  /// No timeout parameter: frames are ≤ 86 bytes, there's no flow control, and both the ESP UART
  /// (128-byte FIFO) and the Linux TTY buffer accept a whole frame immediately. A long block here
  /// would be a driver bug, not a condition to time out on. Implementations loop over partial writes.
  fn write(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;

  /// Waits until the last queued byte has physically left the UART (stop bit included).
  /// Returns `Ok(false)` if `timeout_ms` passed first, which means the UART is stuck.
  ///
  /// Needed because the ACK timeout, echo filtering and half-duplex direction switching all
  /// depend on when transmission *ended*, not when it was queued.
  fn flush(&mut self, timeout_ms: u32) -> Result<bool, Self::Error>;
}

/// Monotonic millisecond clock. ESP: `esp_timer_get_time() / 1000`; Linux: `Instant` since start;
/// tests: a fake clock advanced by the simulated bus.
pub trait Clock {
  /// Milliseconds since an arbitrary, fixed start.
  fn now_ms(&self) -> u64;
}

/// Events produced by the driver for the application.
#[derive(Debug)]
pub enum Event {
  /// A decoded message.
  Message(Message),
  /// The first frame of a traffic pattern not seen before (emitted just before its
  /// [`Event::Message`]). Lets the application log new patterns once, with the full frame.
  NewPattern(Frame),
  /// A submitted command finished.
  CommandDone {
    /// Handle returned by [`Driver::submit`].
    id: TxId,
    /// The command.
    cmd: AnyCommand,
    /// How it finished.
    outcome: TxOutcome,
  },
  /// Bytes that looked like a frame but weren't (already counted in [`FramerStats`]).
  FramingError(FrameError),
  /// `Transport::flush` timed out: the UART didn't finish transmitting.
  TransportStuck,
}

/// Runs Framer + decode + Link over a [`Transport`]. One call to [`Driver::step`] does one
/// read/process/transmit cycle. The firmware calls it in a loop on the bus thread.
///
/// Each `step`:
/// 1. `read` up to 64 bytes (waiting at most `Link::poll`'s `Wait` hint, capped at 20 ms);
///    `Link::on_rx_activity` if any bytes arrived.
/// 2. `Framer::feed`, then drain `next_frame` until `None`; each frame → `decode` →
///    `TrafficStats::record` → `Link::on_message` → `Event::Message`.
/// 3. `Link::poll`: on `Transmit(bytes)`, `write` → `flush(200)` → `Link::on_tx_complete(now)`.
///    If `flush` returns `false`, emit `Event::TransportStuck`; the command is retried on its normal schedule.
/// 4. Drain `Link::take_outcome` → `Event::CommandDone`.
pub struct Driver<T: Transport, C: Clock> {
  transport: T,
  clock: C,
  framer: Framer<256>,
  link: Link,
  traffic: TrafficStats,
  rx_buf: [u8; RX_CHUNK],
  next_wait_ms: u32,
}

impl<T: Transport, C: Clock> Driver<T, C> {
  /// Creates a driver.
  pub fn new(transport: T, clock: C, config: LinkConfig) -> Self {
    Driver {
      transport,
      clock,
      framer: Framer::new(),
      link: Link::new(config),
      traffic: TrafficStats::default(),
      rx_buf: [0; RX_CHUNK],
      next_wait_ms: MAX_READ_WAIT_MS,
    }
  }

  /// Submits a command (forwards to [`Link::submit`]).
  pub fn submit(&mut self, cmd: AnyCommand) -> Result<TxId, LinkError> {
    let id = self.link.submit(cmd)?;
    // Don't sleep a full read timeout before trying to send it.
    self.next_wait_ms = 0;
    Ok(id)
  }

  /// Reads (up to `Link::poll`'s `Wait` hint, max 20 ms), decodes, and transmits if due.
  /// Calls `on_event` for every event produced.
  pub fn step(&mut self, mut on_event: impl FnMut(Event)) -> Result<(), T::Error> {
    // 1. Read.
    let wait = self.next_wait_ms.min(MAX_READ_WAIT_MS);
    let n = self.transport.read(&mut self.rx_buf, wait)?;
    if n > 0 {
      self.link.on_rx_activity(self.clock.now_ms());
    }

    // 2. Frame and decode.
    let mut rest = &self.rx_buf[..n];
    loop {
      let used = self.framer.feed(rest);
      rest = &rest[used..];
      while let Some(result) = self.framer.next_frame() {
        match result {
          Ok(frame) => {
            let header = frame.header;
            let copy = frame.clone();
            let msg = decode(frame);
            if self.traffic.record(&header, &msg) {
              on_event(Event::NewPattern(copy));
            }
            self.link.on_message(&header, &msg, self.clock.now_ms());
            on_event(Event::Message(msg));
          }
          Err(e) => on_event(Event::FramingError(e)),
        }
      }
      if rest.is_empty() {
        break;
      }
    }

    // 3. Transmit if due.
    let now = self.clock.now_ms();
    let mut tx = [0u8; MAX_WIRE];
    let tx_len = match self.link.poll(now) {
      LinkAction::Transmit(bytes) => {
        tx[..bytes.len()].copy_from_slice(bytes);
        Some(bytes.len())
      }
      LinkAction::Wait { max_ms } => {
        self.next_wait_ms = max_ms;
        None
      }
    };
    if let Some(len) = tx_len {
      self.transport.write(&tx[..len])?;
      if !self.transport.flush(FLUSH_TIMEOUT_MS)? {
        on_event(Event::TransportStuck);
      }
      self.link.on_tx_complete(self.clock.now_ms());
      self.next_wait_ms = MAX_READ_WAIT_MS;
    }

    // 4. Outcomes.
    while let Some((id, cmd, outcome)) = self.link.take_outcome() {
      on_event(Event::CommandDone { id, cmd, outcome });
    }
    Ok(())
  }

  /// Framer counters.
  pub fn framer_stats(&mut self) -> &mut FramerStats {
    self.framer.stats_mut()
  }

  /// Link counters.
  pub fn link_stats(&self) -> LinkStats {
    self.link.stats()
  }

  /// Resets the link counters and returns their previous values (for periodic reporting).
  pub fn take_link_stats(&mut self) -> LinkStats {
    self.link.take_stats()
  }

  /// Updated by `step` for every decoded message.
  pub fn traffic_stats(&mut self) -> &mut TrafficStats {
    &mut self.traffic
  }

  /// The link layer, e.g. to read the learned SUB byte.
  pub fn link(&self) -> &Link {
    &self.link
  }
}

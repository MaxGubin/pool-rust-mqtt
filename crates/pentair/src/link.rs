//! Link layer: outbound queue, ACK matching, timeouts and retries.

use heapless::Deque;

use crate::{
  address::Address,
  command::AnyCommand,
  error::LinkError,
  frame::{Frame, Header, MAX_A5_PAYLOAD},
  message::Message,
  trace,
};

/// Largest A5 frame on the wire.
const MAX_WIRE: usize = MAX_A5_PAYLOAD + 11;
/// Pending (not yet in flight) commands.
const QUEUE_LEN: usize = 8;
/// Completed commands waiting for [`Link::take_outcome`]. When full, the oldest is dropped.
const OUTCOMES_LEN: usize = 16;

/// Configuration for [`Link`].
#[derive(Clone, Copy, Debug)]
pub struct LinkConfig {
  /// Our source address. Default [`Address::DEFAULT_BRIDGE`] (33).
  pub our_addr: Address,
  /// SUB byte to use until one is learned from a controller status frame. Default 0x01.
  pub default_sub: u8,
  /// Minimum bus silence (since last RX or TX byte) before we transmit. Default 30 ms.
  pub idle_before_tx_ms: u32,
}

impl Default for LinkConfig {
  fn default() -> Self {
    LinkConfig { our_addr: Address::DEFAULT_BRIDGE, default_sub: 0x01, idle_before_tx_ms: 30 }
  }
}

/// Handle returned by [`Link::submit`], used to correlate results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxId(pub u32);

/// Final result of a submitted command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxOutcome {
  /// The matching response arrived after `attempts` transmissions.
  Acked {
    /// Transmissions made, including the first.
    attempts: u8,
  },
  /// No matching response after all retries.
  TimedOut {
    /// Transmissions made, including the first.
    attempts: u8,
  },
  /// Panel is in service mode; rejected without sending.
  Rejected,
}

/// What the caller should do after [`Link::poll`].
#[derive(Debug, PartialEq, Eq)]
pub enum LinkAction<'a> {
  /// Write these bytes to the UART now.
  Transmit(&'a [u8]),
  /// Nothing to do. Call `poll` again after at most this many ms.
  /// `u32::MAX` means nothing is pending.
  Wait {
    /// Upper bound on the time until `poll` has something to do.
    max_ms: u32,
  },
}

/// Link counters (published to MQTT as part of `pool/diag`).
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkStats {
  /// Transmissions, including retries.
  pub sent: u32,
  /// Retransmissions.
  pub retries: u32,
  /// Commands acknowledged.
  pub acked: u32,
  /// Commands that ran out of retries.
  pub timed_out: u32,
}

struct InFlight {
  id: TxId,
  cmd: AnyCommand,
  /// Transmissions so far.
  attempts: u8,
  /// When the current attempt times out. `None` until the first transmission.
  deadline_ms: Option<u64>,
}

/// Pentair link layer: one command in flight at a time, ACK matching, timeouts and retries.
///
/// Pure state machine. The caller supplies time as a monotonic millisecond counter and
/// performs the I/O, so the same code runs on the device and in simulated-time tests.
///
/// Lifecycle per command:
/// `submit` → queued → (bus idle ≥ `idle_before_tx_ms`) → `Transmit` → waiting
///   → matching response: `Acked`
///   → `timeout_ms` passes: retransmit, up to `retries`, then `TimedOut`
pub struct Link {
  config: LinkConfig,
  sub: u8,
  queue: Deque<(TxId, AnyCommand), QUEUE_LEN>,
  in_flight: Option<InFlight>,
  tx_buf: [u8; MAX_WIRE],
  tx_len: usize,
  last_activity_ms: Option<u64>,
  outcomes: Deque<(TxId, AnyCommand, TxOutcome), OUTCOMES_LEN>,
  next_id: u32,
  service_mode: bool,
  stats: LinkStats,
}

impl Link {
  /// Creates an idle link.
  pub fn new(config: LinkConfig) -> Self {
    Link {
      config,
      sub: config.default_sub,
      queue: Deque::new(),
      in_flight: None,
      tx_buf: [0; MAX_WIRE],
      tx_len: 0,
      last_activity_ms: None,
      outcomes: Deque::new(),
      next_id: 0,
      service_mode: false,
      stats: LinkStats::default(),
    }
  }

  /// Queues a command. Fails with [`LinkError::QueueFull`] if 8 commands are pending.
  pub fn submit(&mut self, cmd: AnyCommand) -> Result<TxId, LinkError> {
    let id = TxId(self.next_id);
    self.queue.push_back((id, cmd)).map_err(|_| LinkError::QueueFull)?;
    self.next_id = self.next_id.wrapping_add(1);
    Ok(id)
  }

  /// Call for **every** decoded message, with the header of the frame it was decoded from. It:
  /// - records bus activity (for idle detection);
  /// - learns `sub` from controller status frames;
  /// - ignores our own echoed frames (`src == our_addr`);
  /// - completes the in-flight command when its response arrives.
  pub fn on_message(&mut self, header: &Header, msg: &Message, now_ms: u64) {
    if header.src == self.config.our_addr {
      // Our own transmission echoed back by the transceiver.
      return;
    }
    self.mark_activity(now_ms);
    if let Message::ControllerStatus(status) = msg {
      self.sub = header.sub;
      self.service_mode = status.mode.service;
    }
    let completed = match &self.in_flight {
      Some(f) => f.deadline_ms.is_some() && f.cmd.is_response(msg, self.config.our_addr),
      None => false,
    };
    if completed && let Some(f) = self.in_flight.take() {
      trace!("link: command {:?} acked after {} attempt(s)", f.cmd, f.attempts);
      self.stats.acked += 1;
      self.push_outcome(f.id, f.cmd, TxOutcome::Acked { attempts: f.attempts });
    }
  }

  /// Call when raw bytes were received, even if they didn't complete a frame
  /// (keeps idle detection accurate during long frames).
  pub fn on_rx_activity(&mut self, now_ms: u64) {
    self.mark_activity(now_ms);
  }

  /// Advances timers. Returns bytes to transmit, or how long the caller may sleep.
  pub fn poll(&mut self, now_ms: u64) -> LinkAction<'_> {
    loop {
      if self.in_flight.is_none() {
        let Some((id, cmd)) = self.queue.pop_front() else {
          return LinkAction::Wait { max_ms: u32::MAX };
        };
        if self.service_mode {
          trace!("link: panel in service mode, rejecting {:?}", cmd);
          self.push_outcome(id, cmd, TxOutcome::Rejected);
          continue;
        }
        self.in_flight = Some(InFlight { id, cmd, attempts: 0, deadline_ms: None });
      }
      let Some(f) = self.in_flight.as_ref() else { continue };

      if let Some(deadline) = f.deadline_ms {
        if now_ms < deadline {
          return LinkAction::Wait { max_ms: clamp_ms(deadline - now_ms) };
        }
        if f.attempts > f.cmd.retries() {
          let (id, cmd, attempts) = (f.id, f.cmd, f.attempts);
          trace!("link: command {:?} timed out after {} attempt(s)", cmd, attempts);
          self.in_flight = None;
          self.stats.timed_out += 1;
          self.push_outcome(id, cmd, TxOutcome::TimedOut { attempts });
          continue;
        }
      }

      // First transmission or retry: wait for the bus to be idle.
      if let Some(remaining) = self.idle_remaining(now_ms) {
        return LinkAction::Wait { max_ms: remaining };
      }
      return self.transmit(now_ms);
    }
  }

  /// Call after the bytes from `Transmit` have physically left the UART
  /// ([`crate::Transport::flush`]). The ACK timeout starts here, not when the bytes were queued,
  /// because a frame takes about 14 ms (13 bytes) to 90 ms (86 bytes) on the wire at 9600 baud.
  /// It also marks the bus as busy until `now_ms`, for idle detection and echo filtering.
  pub fn on_tx_complete(&mut self, now_ms: u64) {
    if let Some(f) = self.in_flight.as_mut()
      && f.deadline_ms.is_some()
    {
      f.deadline_ms = Some(now_ms + f.cmd.timeout_ms() as u64);
    }
    self.mark_activity(now_ms);
  }

  /// Drains completed commands.
  pub fn take_outcome(&mut self) -> Option<(TxId, AnyCommand, TxOutcome)> {
    self.outcomes.pop_front()
  }

  /// Currently used SUB byte (learned or default).
  pub fn sub(&self) -> u8 {
    self.sub
  }

  /// Link counters.
  pub fn stats(&self) -> LinkStats {
    self.stats
  }

  /// Resets the counters (for periodic reporting) and returns their previous values.
  pub fn take_stats(&mut self) -> LinkStats {
    core::mem::take(&mut self.stats)
  }

  fn transmit(&mut self, now_ms: u64) -> LinkAction<'_> {
    let Some(f) = self.in_flight.as_mut() else { return LinkAction::Wait { max_ms: u32::MAX } };
    let frame = Frame::a5(
      self.sub,
      Address::CONTROLLER,
      self.config.our_addr,
      f.cmd.action(),
      &f.cmd.payload(),
    );
    // Commands have short, fixed payloads, so building and encoding can't fail.
    let len = frame.and_then(|fr| fr.encode(&mut self.tx_buf)).unwrap_or_default();
    f.attempts += 1;
    // Fallback deadline in case the caller never reports `on_tx_complete`.
    f.deadline_ms = Some(now_ms + f.cmd.timeout_ms() as u64);
    self.stats.sent += 1;
    if f.attempts > 1 {
      self.stats.retries += 1;
    }
    trace!("link: transmitting {:?}, attempt {}", f.cmd, f.attempts);
    self.tx_len = len;
    self.last_activity_ms = Some(now_ms);
    LinkAction::Transmit(&self.tx_buf[..self.tx_len])
  }

  /// `None` if the bus has been idle long enough, otherwise the remaining wait in ms.
  fn idle_remaining(&self, now_ms: u64) -> Option<u32> {
    let last = self.last_activity_ms?;
    let elapsed = now_ms.saturating_sub(last);
    let need = self.config.idle_before_tx_ms as u64;
    if elapsed >= need { None } else { Some(clamp_ms(need - elapsed)) }
  }

  fn mark_activity(&mut self, now_ms: u64) {
    self.last_activity_ms = Some(self.last_activity_ms.map_or(now_ms, |t| t.max(now_ms)));
  }

  fn push_outcome(&mut self, id: TxId, cmd: AnyCommand, outcome: TxOutcome) {
    if self.outcomes.is_full() {
      self.outcomes.pop_front();
    }
    let _ = self.outcomes.push_back((id, cmd, outcome));
  }
}

fn clamp_ms(ms: u64) -> u32 {
  ms.min(u32::MAX as u64) as u32
}

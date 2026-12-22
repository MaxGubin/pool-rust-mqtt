//! RS-485 bus thread: runs the `pentair` [`Driver`] over the ESP UART.
//!
//! The bus thread owns the driver and never touches the MQTT client. Commands arrive over a
//! channel; status, command results, the circuit table and periodic diagnostics leave over another.
//!
//! After the first controller status it reads the circuit configuration (see [`Prober`]), and
//! keeps the controller's clock right (see [`ClockSync`]).

use std::{
  sync::mpsc::{Receiver, Sender},
  time::{Duration, Instant},
};

use esp_idf_svc::{
  hal::{delay::TickType, uart::UartDriver},
  sys::{ESP_ERR_TIMEOUT, EspError},
};
use log::*;
use pentair::{
  AnyCommand, CircuitId, Clock, ControllerStatus, Driver, Event, Frame, FramerStats,
  GetCircuitConfig, GetCustomName, LinkConfig, LinkStats, Message, OtherReason, TrafficStats,
  Transport, TxId, TxOutcome,
};

use crate::{
  circuits::{Body, CircuitTable, MAX_CIRCUIT},
  clock_sync::ClockSync,
  mqtt::CommandRefused,
  status_led,
};

/// How often counters are taken and sent as [`BusEvent::Diag`].
const DIAG_INTERVAL: Duration = Duration::from_secs(60);
/// Retry interval when the circuit probe got no or partial answers.
const PROBE_RETRY: Duration = Duration::from_secs(300);
/// Give up on a "Pool / Spa" selection that isn't reached within this time.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Minimum time between body commands: covers the ~2 s the controller takes to report Pool
/// back after Spa off (valves rotating) and the next status broadcast.
const BODY_RESEND: Duration = Duration::from_secs(3);
/// Bus thread stack (frame formatting for logs needs more than the pthread default).
const STACK_SIZE: usize = 8 * 1024;

fn ticks(ms: u32) -> u32 {
  TickType::from(Duration::from_millis(ms as u64)).ticks()
}

/// [`Transport`] over the ESP-IDF UART driver.
///
/// The driver's RX buffer must be ≥ 256 bytes (set in `main.rs`) so a ~250 ms stall of this
/// thread doesn't lose bytes at 9600 baud.
pub struct UartTransport(pub UartDriver<'static>);

impl Transport for UartTransport {
  type Error = EspError;

  fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, EspError> {
    match self.0.read(buf, ticks(timeout_ms)) {
      Err(e) if e.code() == ESP_ERR_TIMEOUT => Ok(0),
      r => r,
    }
  }

  fn write(&mut self, mut bytes: &[u8]) -> Result<(), EspError> {
    while !bytes.is_empty() {
      let n = self.0.write(bytes)?;
      bytes = &bytes[n..];
    }
    Ok(())
  }

  fn flush(&mut self, timeout_ms: u32) -> Result<bool, EspError> {
    match self.0.wait_tx_done(ticks(timeout_ms)) {
      Ok(()) => Ok(true),
      Err(e) if e.code() == ESP_ERR_TIMEOUT => Ok(false),
      Err(e) => Err(e),
    }
  }
}

/// Monotonic clock from `esp_timer_get_time`.
pub struct EspClock;

impl Clock for EspClock {
  fn now_ms(&self) -> u64 {
    // SAFETY: plain FFI call without arguments; valid once ESP-IDF is running.
    (unsafe { esp_idf_svc::sys::esp_timer_get_time() } / 1000) as u64
  }
}

/// What the MQTT side asks the bus thread to do.
#[derive(Clone, Copy, Debug)]
pub enum BusRequest {
  /// Send one command.
  Command(AnyCommand),
  /// Drive the Pool/Spa circuits to this state (may take several commands; see [`Body`]).
  Body(Body),
}

/// What the bus thread reports to the MQTT side.
pub enum BusEvent {
  /// A controller status broadcast.
  Status(ControllerStatus),
  /// A submitted command finished.
  CommandDone { cmd: AnyCommand, outcome: TxOutcome },
  /// Counters for the last reporting period (`take()` on each stats struct).
  Diag { framer: FramerStats, traffic: TrafficStats, link: LinkStats },
  /// The circuit table, after the startup probe and whenever it changes later.
  Circuits(CircuitTable),
  /// A "Pool / Spa" selection was not reached (timeout, or panel in service mode).
  BodyFailed { target: Body, reason: &'static str },
  /// A frame that wasn't decoded (published to `pool/bus/unknown`).
  Unknown { frame: Frame, reason: OtherReason },
  /// Not from the bus: the MQTT thread refused a circuit command before it reached the bus.
  /// Sent here because the MQTT thread can't publish itself (see `main.rs`).
  CommandRefused { topic: String, on: bool, why: CommandRefused },
}

/// Drives Pool/Spa toward the selected [`Body`]: one command at a time, re-evaluated against
/// each new status, so controller interlocks (pool resuming after spa off, cleaner stopping
/// before the pool) are handled by simply sending the next needed step.
struct BodyControl {
  target: Option<Body>,
  started: Instant,
  last_sent: Option<Instant>,
  pending: Option<TxId>,
}

impl BodyControl {
  fn new() -> Self {
    BodyControl { target: None, started: Instant::now(), last_sent: None, pending: None }
  }

  fn select(&mut self, target: Body) {
    info!("Pool/Spa: selecting {}", target.label());
    self.target = Some(target);
    self.started = Instant::now();
    self.last_sent = None;
  }

  /// Returns true if `id` was a body command.
  fn on_done(&mut self, id: TxId, outcome: TxOutcome, events: &Sender<BusEvent>) -> bool {
    if self.pending != Some(id) {
      return false;
    }
    self.pending = None;
    if outcome == TxOutcome::Rejected
      && let Some(target) = self.target.take()
    {
      warn!("Pool/Spa: {} rejected, panel is in service mode", target.label());
      let _ = events.send(BusEvent::BodyFailed { target, reason: "rejected" });
    }
    true
  }

  fn poll<T: Transport, C: Clock>(
    &mut self,
    driver: &mut Driver<T, C>,
    status: Option<&ControllerStatus>,
    events: &Sender<BusEvent>,
  ) {
    let (Some(target), Some(status)) = (self.target, status) else { return };
    if self.pending.is_some() {
      return;
    }
    let Some(cmd) = target.next_step(&status.circuits) else {
      info!("Pool/Spa: {} reached", target.label());
      self.target = None;
      return;
    };
    if self.started.elapsed() >= BODY_TIMEOUT {
      warn!("Pool/Spa: {} not reached within {} s", target.label(), BODY_TIMEOUT.as_secs());
      self.target = None;
      let _ = events.send(BusEvent::BodyFailed { target, reason: "timed_out" });
      return;
    }
    if self.last_sent.is_some_and(|t| t.elapsed() < BODY_RESEND) {
      return;
    }
    match driver.submit(AnyCommand::SetCircuit(cmd)) {
      Ok(id) => {
        info!("Pool/Spa: {} → sending {:?}", target.label(), cmd);
        self.pending = Some(id);
        self.last_sent = Some(Instant::now());
      }
      Err(err) => warn!("Pool/Spa: can't queue {:?}: {}", cmd, err),
    }
  }
}

/// Reads the circuit configuration: one request at a time (circuits 1..=MAX_CIRCUIT, then the
/// custom names they reference), so it never fills the link queue or delays user commands much.
///
/// Config replies that arrive at any time (the indoor panel's own queries at boot, or a change
/// made on the panel) also update the table; it is re-sent only when it actually changed.
struct Prober {
  table: CircuitTable,
  /// Requests still to send in this round.
  todo: Vec<AnyCommand>,
  /// The request in flight.
  pending: Option<TxId>,
  /// A round is running (names are queued once the circuit requests are done).
  running: bool,
  names_queued: bool,
  /// Requests in this round that got no reply.
  failed: u32,
  /// Requests in this round that were acknowledged.
  acked: u32,
  /// When to start the next round. `None`: wait for the first controller status.
  next_round: Option<Instant>,
  /// The table changed since it was last sent.
  dirty: bool,
}

impl Prober {
  fn new() -> Self {
    Prober {
      table: CircuitTable::default(),
      todo: Vec::new(),
      pending: None,
      running: false,
      names_queued: false,
      failed: 0,
      acked: 0,
      next_round: None,
      dirty: false,
    }
  }

  /// Called for every controller status: the first one schedules the probe.
  fn on_status(&mut self) {
    if self.next_round.is_none() && !self.running {
      self.next_round = Some(Instant::now());
    }
  }

  fn on_message(&mut self, msg: &Message) {
    let changed = match msg {
      Message::CircuitConfig(c) => self.table.update_config(*c),
      Message::CustomName(n) => self.table.update_name(n),
      _ => false,
    };
    self.dirty |= changed;
    // A new custom name slot seen outside a round: fetch it.
    if changed && !self.running && matches!(msg, Message::CircuitConfig(_)) {
      for slot in self.table.missing_name_slots() {
        self.todo.push(AnyCommand::GetCustomName(GetCustomName { slot }));
      }
    }
  }

  fn on_done(&mut self, id: TxId, outcome: TxOutcome) {
    if self.pending == Some(id) {
      self.pending = None;
      if matches!(outcome, TxOutcome::Acked { .. }) {
        self.acked += 1;
      } else {
        self.failed += 1;
      }
    }
  }

  /// Next request to submit, if any; also finishes rounds and returns the table when it should
  /// be sent.
  fn poll<T: Transport, C: Clock>(&mut self, driver: &mut Driver<T, C>) -> Option<CircuitTable> {
    if !self.running && self.next_round.is_some_and(|t| Instant::now() >= t) {
      info!("Reading circuit configuration (circuits 1..={})", MAX_CIRCUIT);
      self.running = true;
      self.names_queued = false;
      self.failed = 0;
      self.acked = 0;
      self.next_round = None;
      self.todo = (1..=MAX_CIRCUIT)
        .rev()
        .map(|id| AnyCommand::GetCircuitConfig(GetCircuitConfig { circuit: CircuitId(id) }))
        .collect();
    }
    if self.pending.is_none() {
      if let Some(cmd) = self.todo.pop() {
        match driver.submit(cmd) {
          Ok(id) => self.pending = Some(id),
          Err(err) => {
            warn!("Circuit probe: can't queue {:?}: {}", cmd, err);
            self.todo.push(cmd);
          }
        }
      } else if self.running && !self.names_queued {
        self.names_queued = true;
        self.todo = self
          .table
          .missing_name_slots()
          .into_iter()
          .rev()
          .map(|slot| AnyCommand::GetCustomName(GetCustomName { slot }))
          .collect();
        return None;
      } else if self.running {
        self.running = false;
        if self.failed > 0 && self.acked == 0 {
          // The controller is heard (the probe starts on its first status) but answers nothing.
          error!(
            "Circuit probe: none of {} request(s) answered; check the RS-485 transmit path \
             (DI on GPIO22, DE/RE, the module)",
            self.failed
          );
          status_led::set_bus_tx_failed(true);
        }
        if self.failed > 0 {
          warn!(
            "Circuit probe: {} request(s) unanswered, {} circuit(s) known; retrying in {} s",
            self.failed,
            self.table.known(),
            PROBE_RETRY.as_secs()
          );
          self.next_round = Some(Instant::now() + PROBE_RETRY);
        } else {
          info!("Circuit probe complete: {} circuit(s)", self.table.known());
        }
      }
    }
    // Send the table when a round is not mid-way (avoids publishing half a table at boot).
    if self.dirty && !self.running && !self.table.is_empty() {
      self.dirty = false;
      return Some(self.table.clone());
    }
    None
  }
}

/// Spawns the bus thread.
pub fn spawn(uart: UartDriver<'static>, commands: Receiver<BusRequest>, events: Sender<BusEvent>) {
  let spawned = std::thread::Builder::new()
    .name("pentair-bus".into())
    .stack_size(STACK_SIZE)
    .spawn(move || run(uart, commands, events));
  if let Err(err) = spawned {
    error!("Failed to spawn the bus thread: {:?}", err);
  }
}

fn run(uart: UartDriver<'static>, commands: Receiver<BusRequest>, events: Sender<BusEvent>) {
  let mut driver = Driver::new(UartTransport(uart), EspClock, LinkConfig::default());
  let mut last_status: Option<ControllerStatus> = None;
  let mut last_diag = Instant::now();
  let mut prober = Prober::new();
  let mut body = BodyControl::new();
  let mut clock = ClockSync::new();
  // Circuit commands from MQTT still in the link (for the blue status LED).
  let mut user_in_flight = 0u32;
  info!("Pentair bus thread running (address {})", LinkConfig::default().our_addr.0);

  loop {
    while let Ok(req) = commands.try_recv() {
      let cmd = match req {
        BusRequest::Command(cmd) => cmd,
        BusRequest::Body(target) => {
          body.select(target);
          continue;
        }
      };
      let cmd = match (cmd, &last_status) {
        (AnyCommand::SetCircuit(c), Some(status)) => AnyCommand::SetCircuit(c.adjusted_for(status)),
        (cmd, _) => cmd,
      };
      match driver.submit(cmd) {
        Ok(id) => {
          info!("Queued {:?} (tx {})", cmd, id.0);
          user_in_flight += 1;
        }
        Err(err) => warn!("Dropping {:?}: {}", cmd, err),
      }
    }

    let step = driver.step(|ev| {
      match &ev {
        Event::Message(Message::ControllerStatus(_)) => {
          status_led::bus_status_received();
          prober.on_status();
          clock.on_status();
        }
        Event::Message(msg) => {
          prober.on_message(msg);
          clock.on_message(msg);
        }
        Event::CommandDone { id, cmd, outcome } => {
          if matches!(outcome, TxOutcome::Acked { .. }) {
            status_led::set_bus_tx_failed(false);
          }
          let was_body_command = body.on_done(*id, *outcome, &events);
          if was_body_command || clock.on_done(*id, *outcome) {
          } else if matches!(cmd, AnyCommand::SetCircuit(_)) {
            user_in_flight = user_in_flight.saturating_sub(1);
          } else {
            prober.on_done(*id, *outcome);
          }
        }
        _ => {}
      }
      handle(ev, &mut last_status, &events)
    });
    if let Err(err) = step {
      error!("UART error: {:?}", err);
      std::thread::sleep(Duration::from_millis(100));
    }

    body.poll(&mut driver, last_status.as_ref(), &events);
    status_led::set_busy(user_in_flight > 0 || body.target.is_some());

    if let Some(table) = prober.poll(&mut driver) {
      let _ = events.send(BusEvent::Circuits(table));
    }
    clock.poll(&mut driver);

    if last_diag.elapsed() >= DIAG_INTERVAL {
      last_diag = Instant::now();
      let framer = driver.framer_stats().take();
      let traffic = driver.traffic_stats().take();
      let link = driver.take_link_stats();
      let _ = events.send(BusEvent::Diag { framer, traffic, link });
    }
  }
}

/// Applies the logging policy (design doc §5) and forwards what the MQTT side needs.
fn handle(ev: Event, last_status: &mut Option<ControllerStatus>, events: &Sender<BusEvent>) {
  match ev {
    Event::NewPattern(frame) => info!("New traffic pattern: {:?}", frame),
    Event::Message(Message::ControllerStatus(status)) => {
      *last_status = Some(status);
      let _ = events.send(BusEvent::Status(status));
    }
    Event::Message(Message::Other { frame, reason }) => {
      match reason {
        OtherReason::Malformed(err) => warn!("Malformed frame {:?}: {}", frame, err),
        _ => trace!("{:?}", frame),
      }
      let _ = events.send(BusEvent::Unknown { frame, reason });
    }
    Event::Message(msg) => trace!("{:?}", msg),
    Event::FramingError(err) => debug!("Framing error: {}", err),
    Event::TransportStuck => warn!("UART transmission did not finish (flush timed out)"),
    Event::CommandDone { cmd, outcome, .. } if !matches!(cmd, AnyCommand::SetCircuit(_)) => {
      // Circuit probe requests: the prober reports the summary.
      debug!("{:?}: {:?}", cmd, outcome);
    }
    Event::CommandDone { cmd, outcome, .. } => {
      match outcome {
        TxOutcome::Acked { attempts } => {
          info!("{:?} acknowledged after {} attempt(s)", cmd, attempts)
        }
        TxOutcome::TimedOut { attempts } => {
          warn!("{:?} timed out after {} attempt(s)", cmd, attempts)
        }
        TxOutcome::Rejected => warn!("{:?} rejected: panel is in service mode", cmd),
      }
      let _ = events.send(BusEvent::CommandDone { cmd, outcome });
    }
  }
}

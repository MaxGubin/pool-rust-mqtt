//! `pentair-sim`: bench test for the pool-controller firmware.
//!
//! Plays the role of the Pentair controller (address 16) on an RS-485 bus made of a USB RS-485
//! adapter and the ESP32, so the firmware can be checked before it's connected to the real pool:
//!
//! - broadcasts controller status (action 2) every 2 s, from a simulated pool state;
//! - answers the bridge's `SetCircuit` (action 134) with an ACK and applies it to the state,
//!   so the next status shows the change (as the real panel does);
//! - answers circuit config requests (actions 203/202) from a fixed table, for
//!   `pentair-sniff probe` and the firmware's startup circuit discovery (same table as the real panel);
//! - reproduces the shared-body interlocks seen on the real panel: Spa on turns Pool off, Spa off
//!   brings Pool back after ~2 s, "Pool on" is ignored while Spa is on, and "Pool off" with the
//!   cleaner running only stops the cleaner;
//! - scenarios exercise retries, timeouts, service-mode rejection and framing-error recovery.
//!
//! Wiring: adapter A ↔ module A, adapter B ↔ module B, GND ↔ GND.
//!
//! This tool impersonates the controller **only for bench testing**. Never connect it to the
//! real pool bus: two controllers on one bus would conflict.

use std::{
  io::{self, Read, Write},
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use clap::{Parser, ValueEnum};
use pentair::{
  Address, CircuitConfig, CircuitFunction, CircuitId, CircuitName, CircuitSet, CustomName, Frame,
  Framer, Message, decode,
};

/// Master cleaner circuit on the real panel.
const CLEANER: CircuitId = CircuitId(7);
/// Device name for the ESP's default bridge address.
const BRIDGE: Address = Address::DEFAULT_BRIDGE;

#[derive(Parser)]
#[command(
  version,
  about = "Simulate a Pentair controller to bench-test the pool-controller firmware"
)]
struct Cli {
  /// Serial device of the USB RS-485 adapter.
  #[arg(long, default_value = "/dev/ttyUSB0")]
  port: String,
  /// Test scenario.
  #[arg(long, value_enum, default_value_t = Scenario::Normal)]
  scenario: Scenario,
  /// Interval between status broadcasts.
  #[arg(long, default_value_t = 2000)]
  status_interval_ms: u64,
  /// Pool water temperature (°F) reported in status.
  #[arg(long, default_value_t = 78)]
  water: u8,
  /// Air temperature (°F) reported in status.
  #[arg(long, default_value_t = 65)]
  air: u8,
  /// Circuits that are on at start (comma-separated ids; 6 = Pool, 1 = Spa, 2 = light).
  #[arg(long, value_delimiter = ',', default_value = "6")]
  circuits: Vec<u8>,
  /// Delay before answering a command with an ACK.
  #[arg(long, default_value_t = 20)]
  ack_delay_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Scenario {
  /// ACK every command and apply it to the simulated state.
  Normal,
  /// Never ACK: the firmware should send 4 times (~1 s apart), then report a timeout.
  NoAck,
  /// Ignore the first attempt, ACK the second: the firmware should log "acknowledged after 2 attempt(s)".
  AckOnRetry,
  /// Report service mode in status: the firmware should reject commands without transmitting.
  Service,
  /// Like `normal`, plus garbage, corrupted and unknown frames between status broadcasts.
  Noise,
}

impl Scenario {
  fn expectations(self) -> &'static str {
    match self {
      Scenario::Normal => {
        "Expect: HA 'Pool Water Temperature' = --water, 'Pool Pump' on (circuit 6).\n\
         Toggle 'Pool Light' in HA → a SetCircuit{circuit 2} line here, an ACK sent, and the light\n\
         state in HA follows on the next status. ESP log: 'acknowledged after 1 attempt(s)'."
      }
      Scenario::NoAck => {
        "Toggle 'Pool Light' in HA → 4 SetCircuit lines here ~1 s apart, no ACK.\n\
         ESP log: 'timed out after 4 attempt(s)'; MQTT pool/command/result: {\"outcome\":\"timed_out\",\"attempts\":4}."
      }
      Scenario::AckOnRetry => {
        "Toggle 'Pool Light' in HA → first SetCircuit ignored, second ACKed.\n\
         ESP log: 'acknowledged after 2 attempt(s)'; pool/diag tx_retries rises."
      }
      Scenario::Service => {
        "Toggle 'Pool Light' in HA → NOTHING arrives here.\n\
         ESP log: 'rejected: panel is in service mode'; pool/command/result: {\"outcome\":\"rejected\"}."
      }
      Scenario::Noise => {
        "Same as normal, but every status is preceded by noise. Status must still be decoded.\n\
         ESP log: 'New traffic pattern' for actions 109/210 once; after 60 s pool/diag shows\n\
         bad_checksum > 0, overlength > 0, bytes_skipped > 0, malformed = 0."
      }
    }
  }
}

/// Circuit table reported to config requests: (circuit, function, name index), copied from the
/// real panel (`pentair-sniff probe`, 2026-11-29). Circuits 1..=20 exist; the ones not listed
/// are reported like the real panel does: `Generic` named "NOT USED" (0).
const CIRCUIT_TABLE: [(u8, CircuitFunction, u8); 15] = [
  (1, CircuitFunction::Spa, 72),           // SPA
  (2, CircuitFunction::Generic, 46),       // JETS
  (3, CircuitFunction::Generic, 27),       // EDGE PUMP
  (4, CircuitFunction::IntelliBrite, 63),  // POOL LIGHT
  (5, CircuitFunction::IntelliBrite, 74),  // SPA LIGHT
  (6, CircuitFunction::Pool, 61),          // POOL
  (7, CircuitFunction::MasterCleaner, 22), // CLEANER
  (8, CircuitFunction::Generic, 8),        // AUX 6
  (9, CircuitFunction::Generic, 9),        // AUX 7
  (10, CircuitFunction::Generic, 10),      // AUX 8
  (11, CircuitFunction::Generic, 27),      // EDGE PUMP
  (12, CircuitFunction::Generic, 200),     // custom slot 0
  (13, CircuitFunction::Generic, 92),      // YARD LIGHT
  (14, CircuitFunction::Generic, 201),     // custom slot 1
  (15, CircuitFunction::Generic, 7),       // AUX 5
];
/// Custom names by slot.
const CUSTOM_NAMES: [&str; 2] = ["EDGE PUMP2", "TREE LITES"];
/// Highest circuit id the simulated panel answers for.
const MAX_CIRCUIT: u8 = 20;

/// The simulated panel's definition of `id`, or `None` if it has no such circuit.
fn circuit_config(id: u8) -> Option<CircuitConfig> {
  if !(1..=MAX_CIRCUIT).contains(&id) {
    return None;
  }
  let (function, name) = CIRCUIT_TABLE
    .iter()
    .find(|(c, ..)| *c == id)
    .map(|&(_, f, n)| (f, n))
    .unwrap_or((CircuitFunction::Generic, 0));
  Some(CircuitConfig {
    circuit: CircuitId(id),
    function,
    freeze: id == 1 || id == 6,
    name: CircuitName::from_index(name),
  })
}

/// The simulated panel's custom name in `slot`.
fn custom_name(slot: u8) -> Option<CustomName> {
  let text = CUSTOM_NAMES.get(slot as usize)?;
  Some(CustomName { slot, name: heapless::String::try_from(*text).ok()? })
}

/// Simulated pool state, as the controller would report it.
struct PoolSim {
  circuits: CircuitSet,
  water: u8,
  air: u8,
  service: bool,
  /// Status byte 10: 0x43 pool, 0x4B spa (bit 0x08 = valves on spa side), as on the real panel.
  valve: u8,
  /// Pool was on when Spa was turned on: restore it when Spa goes off.
  pool_before_spa: bool,
}

impl PoolSim {
  fn set(&mut self, id: CircuitId, on: bool) {
    let bit = 1u64 << (id.0.saturating_sub(1));
    let bits = if on { self.circuits.bits() | bit } else { self.circuits.bits() & !bit };
    self.circuits = CircuitSet::from_bitmap(bits.to_le_bytes()[..5].try_into().unwrap());
  }

  /// Applies a circuit command the way the real shared-body panel does. Returns true if Pool
  /// should come back ~2 s later (Spa turned off after Pool was running).
  fn apply(&mut self, id: CircuitId, on: bool) -> bool {
    let spa = self.circuits.is_on(CircuitId::SPA);
    let pool = self.circuits.is_on(CircuitId::POOL);
    match (id, on) {
      (CircuitId::SPA, true) if !spa => {
        self.pool_before_spa = pool;
        self.set(CircuitId::POOL, false);
        self.set(CircuitId::SPA, true);
        self.valve_spa(true);
      }
      (CircuitId::SPA, false) if spa => {
        self.set(CircuitId::SPA, false);
        self.valve_spa(false);
        return std::mem::take(&mut self.pool_before_spa);
      }
      (CircuitId::POOL, true) if spa => {
        println!("          (panel ignores Pool on while Spa is on)")
      }
      (CircuitId::POOL, false) if pool && self.circuits.is_on(CLEANER) => {
        println!("          (cleaner running: Pool off only stops the cleaner)");
        self.set(CLEANER, false);
      }
      _ => self.set(id, on),
    }
    false
  }

  fn valve_spa(&mut self, spa: bool) {
    self.valve = if spa { 0x4B } else { 0x43 };
  }

  /// Controller status payload (29 bytes), using the byte map in `pentair::status`.
  fn status_payload(&self) -> [u8; 29] {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut p = [0u8; 29];
    p[0] = ((secs / 3600) % 24) as u8; // hour (UTC)
    p[1] = ((secs / 60) % 60) as u8; // minute
    p[2..7].copy_from_slice(&self.circuits.bits().to_le_bytes()[..5]);
    p[9] = if self.service { 0x01 } else { 0x00 }; // mode flags; bit 0x04 clear = °F
    p[10] = self.valve;
    p[14] = self.water;
    p[15] = self.water; // spa sensor (single body: mirrors pool)
    p[18] = self.air;
    p[19] = self.air.saturating_sub(5); // solar
    p
  }
}

/// Encodes a frame to wire bytes.
fn wire(frame: &Frame) -> Vec<u8> {
  let mut buf = [0u8; 96];
  let n = frame.encode(&mut buf).expect("frame fits");
  buf[..n].to_vec()
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

struct Bus {
  port: Box<dyn serialport::SerialPort>,
  start: Instant,
}

impl Bus {
  fn ts(&self) -> String {
    format!("{:>8.3}", self.start.elapsed().as_secs_f64())
  }

  fn send(&mut self, what: &str, bytes: &[u8]) -> io::Result<()> {
    self.port.write_all(bytes)?;
    self.port.flush()?;
    println!("{}  TX {what:<28} {}", self.ts(), hex(bytes));
    Ok(())
  }
}

/// Noise sent before each status in the `noise` scenario.
fn noise_frames(sub: u8) -> Vec<(&'static str, Vec<u8>)> {
  let mut corrupted =
    wire(&Frame::a5(sub, Address::BROADCAST, Address::CONTROLLER, 2, &[0; 29]).unwrap());
  let last = corrupted.len() - 1;
  corrupted[last] ^= 0x5A;
  vec![
    ("garbage", vec![0x13, 0x37, 0x00, 0xFF, 0x42, 0x10, 0x99, 0xFF, 0xFF]),
    ("corrupted status (bad chk)", corrupted),
    ("overlength header", vec![0xFF, 0x00, 0xFF, 0xA5, sub, 0x0F, 0x10, 0x02, 0xC8, 0x01, 0x02]),
    (
      "unknown action 109",
      wire(&Frame::a5(sub, Address::BROADCAST, Address::CONTROLLER, 109, &[0; 10]).unwrap()),
    ),
    (
      "IntelliChem poll 210",
      wire(&Frame::a5(0, Address(144), Address::CONTROLLER, 210, &[210]).unwrap()),
    ),
  ]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let cli = Cli::parse();
  let port = serialport::new(&cli.port, 9600)
    .data_bits(serialport::DataBits::Eight)
    .parity(serialport::Parity::None)
    .stop_bits(serialport::StopBits::One)
    .flow_control(serialport::FlowControl::None)
    .timeout(Duration::from_millis(10))
    .open()
    .map_err(|e| format!("can't open {}: {e}", cli.port))?;

  let mut bus = Bus { port, start: Instant::now() };
  let mut pool = PoolSim {
    circuits: CircuitSet::default(),
    water: cli.water,
    air: cli.air,
    service: cli.scenario == Scenario::Service,
    pool_before_spa: false,
    valve: 0x43,
  };
  for id in &cli.circuits {
    pool.set(CircuitId(*id), true);
  }
  const SUB: u8 = 0x01; // SUB byte used by the real panel on this bus

  println!("Simulating Pentair controller on {} (9600 8N1). Ctrl-C to stop.", cli.port);
  println!("Bench use only: never connect this to the real pool bus.\n");
  println!("{}\n", cli.scenario.expectations());

  let mut framer: Framer = Framer::new();
  let mut buf = [0u8; 64];
  let mut next_status = Instant::now();
  let mut attempts_seen = 0u32;
  let mut pool_restore: Option<Instant> = None;

  loop {
    if pool_restore.is_some_and(|t| Instant::now() >= t) {
      pool_restore = None;
      println!("{}  (valves back on pool side: Pool resumes)", bus.ts());
      pool.set(CircuitId::POOL, true);
      next_status = Instant::now();
    }

    // Status broadcast (with noise first in the noise scenario).
    if Instant::now() >= next_status {
      next_status = Instant::now() + Duration::from_millis(cli.status_interval_ms);
      if cli.scenario == Scenario::Noise {
        for (what, bytes) in noise_frames(SUB) {
          bus.send(what, &bytes)?;
          thread::sleep(Duration::from_millis(5));
        }
      }
      let status =
        Frame::a5(SUB, Address::BROADCAST, Address::CONTROLLER, 2, &pool.status_payload())?;
      let on: Vec<u8> = pool.circuits.iter_on().map(|c| c.0).collect();
      bus.send(&format!("status circuits={on:?}"), &wire(&status))?;
    }

    // Receive and react.
    let n = match bus.port.read(&mut buf) {
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::TimedOut => 0,
      Err(e) => return Err(e.into()),
    };
    let mut rest = &buf[..n];
    while !rest.is_empty() {
      let used = framer.feed(rest);
      rest = &rest[used..];
      while let Some(result) = framer.next_frame() {
        let frame = match result {
          Ok(f) => f,
          Err(e) => {
            println!("{}  RX framing error: {e}", bus.ts());
            continue;
          }
        };
        if frame.header.src == Address::CONTROLLER {
          continue; // our own transmission echoed by the adapter
        }
        let from = frame.header.src;
        println!("{}  RX {:?}", bus.ts(), frame);
        let mut answer = || {
          attempts_seen += 1;
          match cli.scenario {
            Scenario::Normal | Scenario::Noise => true,
            Scenario::NoAck => false,
            Scenario::AckOnRetry => attempts_seen.is_multiple_of(2),
            Scenario::Service => {
              println!("          ✗ unexpected: firmware should not transmit in service mode");
              false
            }
          }
        };
        match decode(frame) {
          Message::SetCircuit { cmd, .. } => {
            println!(
              "{}     → SetCircuit {{ circuit: {}, on: {} }} from {}",
              bus.ts(),
              cmd.circuit.0,
              cmd.on,
              from.0
            );
            if answer() {
              thread::sleep(Duration::from_millis(cli.ack_delay_ms));
              let ack = Frame::a5(SUB, from, Address::CONTROLLER, 1, &[134])?;
              bus.send("ACK [134]", &wire(&ack))?;
              if pool.apply(cmd.circuit, cmd.on) {
                pool_restore = Some(Instant::now() + Duration::from_secs(2));
              }
              // Report the new state promptly, as the panel does.
              next_status = Instant::now() + Duration::from_millis(100);
            } else {
              println!("{}     (not acknowledging: scenario)", bus.ts());
            }
          }
          Message::GetCircuitConfig { cmd, .. } => {
            println!("{}     → GetCircuitConfig {{ circuit: {} }}", bus.ts(), cmd.circuit.0);
            match circuit_config(cmd.circuit.0) {
              Some(_) if !answer() => println!("{}     (not answering: scenario)", bus.ts()),
              Some(c) => {
                thread::sleep(Duration::from_millis(cli.ack_delay_ms));
                let f =
                  Frame::a5(SUB, from, Address::CONTROLLER, CircuitConfig::ACTION, &c.payload())?;
                bus.send(&format!("circuit {} config", c.circuit.0), &wire(&f))?;
              }
              None => println!("{}     (no such circuit: not answering)", bus.ts()),
            }
          }
          Message::GetCustomName { cmd, .. } => {
            println!("{}     → GetCustomName {{ slot: {} }}", bus.ts(), cmd.slot);
            match custom_name(cmd.slot) {
              Some(_) if !answer() => println!("{}     (not answering: scenario)", bus.ts()),
              Some(n) => {
                thread::sleep(Duration::from_millis(cli.ack_delay_ms));
                let f =
                  Frame::a5(SUB, from, Address::CONTROLLER, CustomName::ACTION, &n.payload())?;
                bus.send(&format!("custom name {}", n.slot), &wire(&f))?;
              }
              None => println!("{}     (no such slot: not answering)", bus.ts()),
            }
          }
          other => println!("{}     → {other:?}", bus.ts()),
        }
        if from != BRIDGE {
          println!(
            "{}     note: sender {} is not the bridge's default address {}",
            bus.ts(),
            from.0,
            BRIDGE.0
          );
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn shared_body_interlocks() {
    use pentair::{CircuitId, CircuitSet};
    let mut p = super::PoolSim {
      circuits: CircuitSet::default(),
      water: 78,
      air: 65,
      service: false,
      valve: 0x43,
      pool_before_spa: false,
    };
    let (pool, spa, cleaner) = (CircuitId::POOL, CircuitId::SPA, super::CLEANER);
    assert!(!p.apply(pool, true));
    assert!(!p.apply(spa, true));
    assert!(p.circuits.is_on(spa) && !p.circuits.is_on(pool));
    assert_eq!(p.status_payload()[10], 0x4B);
    assert!(!p.apply(pool, true), "ignored while spa on");
    assert!(!p.circuits.is_on(pool));
    assert!(p.apply(spa, false), "pool resumes later");
    assert_eq!(p.status_payload()[10], 0x43);
    p.set(pool, true);
    p.set(cleaner, true);
    p.apply(pool, false);
    assert!(p.circuits.is_on(pool) && !p.circuits.is_on(cleaner));
    p.apply(pool, false);
    assert!(!p.circuits.is_on(pool));
  }

  #[test]
  fn config_replies_decode() {
    use pentair::{Address, CircuitFunction, CircuitName, Frame, Message, decode};
    let c = super::circuit_config(14).unwrap();
    let f = Frame::a5(1, Address(33), Address::CONTROLLER, 11, &c.payload()).unwrap();
    assert_eq!(decode(f), Message::CircuitConfig(c));
    assert_eq!(c.function, CircuitFunction::Generic);
    assert_eq!(c.name, CircuitName::Custom(1));
    assert!(!super::circuit_config(16).unwrap().is_used());
    assert!(super::circuit_config(21).is_none());

    let n = super::custom_name(0).unwrap();
    let f = Frame::a5(1, Address(33), Address::CONTROLLER, 10, &n.payload()).unwrap();
    assert_eq!(decode(f), Message::CustomName(n));
    assert!(super::custom_name(2).is_none());
  }

  use super::*;
  use pentair::{ControllerStatus, Decode};

  fn decode_status(pool: &PoolSim) -> ControllerStatus {
    let f =
      Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &pool.status_payload()).unwrap();
    ControllerStatus::decode(&f).unwrap()
  }

  #[test]
  fn status_roundtrips_through_the_real_decoder() {
    let mut pool = PoolSim {
      circuits: CircuitSet::default(),
      water: 78,
      air: 65,
      service: false,
      valve: 0x43,
      pool_before_spa: false,
    };
    pool.set(CircuitId::POOL, true);
    pool.set(CircuitId(2), true);
    let s = decode_status(&pool);
    assert_eq!(s.water.value, 78);
    assert_eq!(s.air.value, 65);
    assert!(s.circuits.is_on(CircuitId::POOL));
    assert!(s.circuits.is_on(CircuitId(2)));
    assert!(!s.mode.service);
    pool.set(CircuitId(2), false);
    assert!(!decode_status(&pool).circuits.is_on(CircuitId(2)));
  }

  #[test]
  fn service_flag() {
    let pool = PoolSim {
      circuits: CircuitSet::default(),
      water: 70,
      air: 60,
      service: true,
      valve: 0x43,
      pool_before_spa: false,
    };
    assert!(decode_status(&pool).mode.service);
  }

  #[test]
  fn noise_is_rejected_or_unknown_but_never_malformed() {
    let mut framer: Framer = Framer::new();
    let mut bytes = Vec::new();
    for (_, b) in noise_frames(1) {
      bytes.extend_from_slice(&b);
    }
    let pool = PoolSim {
      circuits: CircuitSet::default(),
      water: 70,
      air: 60,
      service: false,
      valve: 0x43,
      pool_before_spa: false,
    };
    bytes.extend(wire(
      &Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 2, &pool.status_payload()).unwrap(),
    ));
    framer.feed(&bytes);
    let mut statuses = 0;
    while let Some(r) = framer.next_frame() {
      if let Ok(f) = r {
        let m = decode(f);
        assert!(!m.is_malformed());
        if matches!(m, Message::ControllerStatus(_)) {
          statuses += 1;
        }
      }
    }
    assert_eq!(statuses, 1, "the real status after the noise is still decoded");
    assert!(framer.stats().bad_checksum >= 1);
    assert!(framer.stats().overlength >= 1);
  }
}

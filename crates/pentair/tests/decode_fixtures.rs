//! Decoding tests against the `pool.log` capture (design doc §3.4, §3.5).

mod common;

use common::{STREAM, run};
use pentair::{
  Address, CircuitId, ControllerStatus, FrameKind, Framer, HeatStatus, Message, PanelMode,
  TempUnits, TrafficKey, TrafficStats, decode,
};

fn decoded_capture() -> (Vec<(pentair::Header, Message)>, TrafficStats) {
  let mut fr: Framer = Framer::new();
  let mut stats = TrafficStats::default();
  let mut out = Vec::new();
  for r in run(&mut fr, STREAM.chunks(64)) {
    let frame = r.expect("capture has no framing errors");
    let header = frame.header;
    let msg = decode(frame);
    stats.record(&header, &msg);
    out.push((header, msg));
  }
  (out, stats)
}

#[test]
fn every_frame_decodes_without_panicking() {
  let (msgs, stats) = decoded_capture();
  assert_eq!(msgs.len(), 311);
  assert_eq!(stats.malformed, 0, "no frame in the capture should be malformed");
  assert_eq!(
    stats.decoded + stats.unknown_device + stats.unknown_action + stats.malformed,
    msgs.len() as u32
  );
}

fn count(stats: &TrafficStats, src: u8, dst: u8, action: u8) -> u32 {
  let key = TrafficKey { kind: FrameKind::A5, src: Address(src), dst: Address(dst), action };
  stats.patterns.get(&key).copied().unwrap_or(0)
}

#[test]
fn pattern_table_matches_refactor_plan() {
  // Rows from docs/pentair-refactor-plan.md §2 ("What is on this bus").
  let (_, stats) = decoded_capture();
  assert_eq!(count(&stats, 16, 15, 2), 96, "controller status");
  assert_eq!(count(&stats, 16, 15, 109), 48);
  assert_eq!(count(&stats, 17, 16, 1), 48, "ACK from device 17");
  assert_eq!(count(&stats, 16, 15, 147), 18, "IntelliChem status via controller");
  assert_eq!(count(&stats, 32, 16, 19), 18, "indoor panel requests");
  assert_eq!(count(&stats, 16, 144, 210), 17, "IntelliChem polls");
  for action in [4, 6, 1, 7] {
    assert_eq!(count(&stats, 16, 96, action), 5, "controller → pump action {action}");
    assert_eq!(count(&stats, 96, 16, action), 5, "pump → controller action {action}");
  }
  assert_eq!(count(&stats, 32, 16, 145), 3);
  assert_eq!(count(&stats, 16, 32, 1), 3);
  // 33 distinct patterns in the capture, the table holds 32.
  assert_eq!(stats.patterns.len(), 32);
  assert_eq!(stats.patterns_overflow, 1);
}

#[test]
fn pump_replies_decode() {
  let (msgs, _) = decoded_capture();
  let pumps: Vec<_> = msgs
    .iter()
    .filter_map(|(_, m)| match m {
      Message::PumpStatus { pump, status } => Some((*pump, *status)),
      _ => None,
    })
    .collect();
  assert_eq!(pumps.len(), 5);
  assert!(pumps.iter().all(|(n, _)| *n == 1));
}

/// Golden values for the first status frame in the capture
/// (`FF 00 FF A5 01 0F 10 02 1D 0A 13 64 04 00 00 00 00 00 60 43 00 74 00 48 48 20 33 39 33 …`).
///
/// These were derived from the capture bytes via the byte map; they still need to be confirmed
/// against the panel display or njsPC's decode of the same capture (design doc §6).
#[test]
fn golden_first_status() {
  let (msgs, _) = decoded_capture();
  let status: &ControllerStatus = msgs
    .iter()
    .find_map(|(_, m)| match m {
      Message::ControllerStatus(s) => Some(s),
      _ => None,
    })
    .unwrap();
  assert_eq!((status.hour, status.minute), (10, 19));
  let on: Vec<u8> = status.circuits.iter_on().map(|c| c.0).collect();
  assert_eq!(on, [3, 6, 7, 11]);
  assert!(status.circuits.is_on(CircuitId::POOL));
  assert!(!status.circuits.is_on(CircuitId::SPA));
  assert!(!status.circuits.is_on(CircuitId(2)), "light (circuit 2) off");
  assert_eq!(status.mode, PanelMode::default());
  assert_eq!(status.units, TempUnits::Fahrenheit);
  assert_eq!(status.water.value, 72);
  assert_eq!(status.spa_water.value, 72);
  assert_eq!(status.air.value, 57);
  assert_eq!(status.solar.value, 51);
  assert_eq!(status.pool_heat, HeatStatus::Off);
  assert_eq!(status.spa_heat, HeatStatus::Off);
  assert_eq!(status.valve, 0x43);
  assert_eq!(status.delay, 0x74 & 0x3F);
  assert_eq!(status.heat_mode, 0x07 & 0x33);
}

#[test]
fn every_status_in_capture_is_consistent() {
  let (msgs, _) = decoded_capture();
  let statuses: Vec<_> = msgs
    .iter()
    .filter_map(|(h, m)| match m {
      Message::ControllerStatus(s) => Some((h, s)),
      _ => None,
    })
    .collect();
  assert_eq!(statuses.len(), 96);
  for (h, s) in statuses {
    assert_eq!(h.sub, 0x01, "SUB byte on this bus");
    assert_eq!(s.units, TempUnits::Fahrenheit);
    assert!((40..=110).contains(&s.water.value), "plausible water temp {}", s.water.value);
  }
}

//! Link layer scenarios with a simulated clock (design doc §3.8) and the driver end-to-end
//! test with a simulated bus (design doc §3.9).

mod common;

use std::{cell::Cell, collections::VecDeque, rc::Rc};

use common::fixture_frames;
use pentair::{
  Address, AnyCommand, CircuitId, Clock, Driver, Event, Frame, GetCircuitConfig, Link, LinkAction,
  LinkConfig, LinkError, Message, SetCircuit, Transport, TxOutcome, decode,
};

const US: Address = Address::DEFAULT_BRIDGE;

fn light_on() -> AnyCommand {
  AnyCommand::SetCircuit(SetCircuit { circuit: CircuitId(2), on: true })
}

/// Decodes `frame` and feeds it to the link, the way the driver does.
fn deliver(link: &mut Link, frame: Frame, now: u64) {
  let header = frame.header;
  let msg = decode(frame);
  link.on_message(&header, &msg, now);
}

fn ack(to: Address, action: u8) -> Frame {
  Frame::a5(1, to, Address::CONTROLLER, 1, &[action]).unwrap()
}

fn status(sub: u8, mode_byte: u8) -> Frame {
  let mut p = [0u8; 29];
  p[9] = mode_byte;
  Frame::a5(sub, Address::BROADCAST, Address::CONTROLLER, 2, &p).unwrap()
}

/// Polls and returns the transmitted bytes, if any.
fn poll_tx(link: &mut Link, now: u64) -> Option<Vec<u8>> {
  match link.poll(now) {
    LinkAction::Transmit(b) => Some(b.to_vec()),
    LinkAction::Wait { .. } => None,
  }
}

#[test]
fn ack_on_first_attempt() {
  let mut link = Link::new(LinkConfig::default());
  let id = link.submit(light_on()).unwrap();
  let bytes = poll_tx(&mut link, 0).expect("transmit");
  // FF 00 FF A5 01 10 21 86 02 02 01 + checksum
  assert_eq!(&bytes[..11], &[0xFF, 0x00, 0xFF, 0xA5, 0x01, 0x10, 0x21, 0x86, 0x02, 0x02, 0x01]);
  link.on_tx_complete(14);
  deliver(&mut link, ack(US, 134), 100);
  assert_eq!(link.take_outcome(), Some((id, light_on(), TxOutcome::Acked { attempts: 1 })));
  assert_eq!(link.stats().acked, 1);
}

#[test]
fn config_request_completes_on_matching_reply() {
  let mut link = Link::new(LinkConfig::default());
  let get = AnyCommand::GetCircuitConfig(GetCircuitConfig { circuit: CircuitId(2) });
  let id = link.submit(get).unwrap();
  let bytes = poll_tx(&mut link, 0).expect("transmit");
  // FF 00 FF A5 01 10 21 CB 01 02 + checksum
  assert_eq!(&bytes[..10], &[0xFF, 0x00, 0xFF, 0xA5, 0x01, 0x10, 0x21, 0xCB, 0x01, 0x02]);
  link.on_tx_complete(14);
  // Reply for another circuit (e.g. the indoor panel's own query) doesn't complete it.
  let other = Frame::a5(1, Address(32), Address::CONTROLLER, 11, &[3, 0, 3, 0, 0]).unwrap();
  deliver(&mut link, other, 50);
  assert_eq!(link.take_outcome(), None);
  let reply = Frame::a5(1, US, Address::CONTROLLER, 11, &[2, 16, 63, 0, 0]).unwrap();
  deliver(&mut link, reply, 100);
  assert_eq!(link.take_outcome(), Some((id, get, TxOutcome::Acked { attempts: 1 })));
}

#[test]
fn ack_timer_starts_at_tx_end() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  assert!(poll_tx(&mut link, 0).is_some());
  link.on_tx_complete(90);
  assert!(poll_tx(&mut link, 1000).is_none(), "must not retry at 1000");
  assert!(poll_tx(&mut link, 1089).is_none());
  assert!(poll_tx(&mut link, 1090).is_some(), "retry at 1090");
}

#[test]
fn ack_after_two_timeouts() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  let mut sends = Vec::new();
  for t in (0..=2000).step_by(10) {
    if poll_tx(&mut link, t).is_some() {
      sends.push(t);
      link.on_tx_complete(t);
    }
  }
  assert_eq!(sends, [0, 1000, 2000]);
  deliver(&mut link, ack(US, 134), 2100);
  assert!(matches!(link.take_outcome(), Some((_, _, TxOutcome::Acked { attempts: 3 }))));
  assert_eq!(link.stats().retries, 2);
}

#[test]
fn no_ack_times_out_after_retries() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  let mut sends = Vec::new();
  let mut outcome = None;
  for t in (0..=5000).step_by(10) {
    if poll_tx(&mut link, t).is_some() {
      sends.push(t);
      link.on_tx_complete(t);
    }
    if let Some(o) = link.take_outcome() {
      outcome = Some((t, o.2));
      break;
    }
  }
  assert_eq!(sends, [0, 1000, 2000, 3000]);
  assert_eq!(outcome, Some((4000, TxOutcome::TimedOut { attempts: 4 })));
  assert_eq!(link.stats().timed_out, 1);
}

#[test]
fn ack_for_different_action_is_ignored() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  poll_tx(&mut link, 0).unwrap();
  link.on_tx_complete(14);
  deliver(&mut link, ack(US, 109), 50);
  assert_eq!(link.take_outcome(), None, "still waiting");
}

#[test]
fn ack_addressed_to_indoor_panel_is_ignored() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  poll_tx(&mut link, 0).unwrap();
  link.on_tx_complete(14);
  deliver(&mut link, ack(Address(32), 134), 50);
  assert_eq!(link.take_outcome(), None);
}

#[test]
fn own_echo_is_ignored() {
  let mut link = Link::new(LinkConfig::default());
  link.submit(light_on()).unwrap();
  link.submit(light_on()).unwrap();
  let sent = poll_tx(&mut link, 0).unwrap();
  link.on_tx_complete(14);
  // The transceiver echoes our frame back: not a response…
  let echo = {
    let mut fr: pentair::Framer = pentair::Framer::new();
    fr.feed(&sent);
    fr.next_frame().unwrap().unwrap()
  };
  deliver(&mut link, echo.clone(), 20);
  assert_eq!(link.take_outcome(), None);
  deliver(&mut link, ack(US, 134), 50);
  assert!(link.take_outcome().is_some());
  // …and doesn't count as bus activity: an echo at 70 must not delay the next command.
  deliver(&mut link, echo, 70);
  assert!(poll_tx(&mut link, 80).is_some(), "80 - 50 = 30 ms idle since the ACK");
}

#[test]
fn waits_for_idle_bus() {
  let mut link = Link::new(LinkConfig::default());
  link.on_rx_activity(100);
  link.submit(light_on()).unwrap();
  assert_eq!(link.poll(110), LinkAction::Wait { max_ms: 20 });
  assert!(poll_tx(&mut link, 129).is_none());
  assert!(poll_tx(&mut link, 130).is_some());
}

#[test]
fn sub_is_learned_from_status() {
  let mut link = Link::new(LinkConfig::default());
  assert_eq!(link.sub(), 0x01);
  deliver(&mut link, status(0x21, 0), 0);
  assert_eq!(link.sub(), 0x21);
  link.submit(light_on()).unwrap();
  let bytes = poll_tx(&mut link, 100).unwrap();
  assert_eq!(bytes[4], 0x21);
}

#[test]
fn service_mode_rejects_without_sending() {
  let mut link = Link::new(LinkConfig::default());
  deliver(&mut link, status(0x01, 0x01), 0);
  let id = link.submit(light_on()).unwrap();
  assert!(poll_tx(&mut link, 100).is_none());
  assert_eq!(link.take_outcome(), Some((id, light_on(), TxOutcome::Rejected)));
  assert_eq!(link.stats().sent, 0);
}

#[test]
fn queue_full() {
  let mut link = Link::new(LinkConfig::default());
  for _ in 0..8 {
    link.submit(light_on()).unwrap();
  }
  assert_eq!(link.submit(light_on()), Err(LinkError::QueueFull));
}

// ------------------------------------------------------------------ driver end-to-end

/// Shared fake clock.
#[derive(Clone, Default)]
struct FakeClock(Rc<Cell<u64>>);

impl FakeClock {
  fn advance(&self, ms: u64) {
    self.0.set(self.0.get() + ms);
  }
}

impl Clock for FakeClock {
  fn now_ms(&self) -> u64 {
    self.0.get()
  }
}

enum Chunk {
  Data(Vec<u8>),
  Gap(u64),
}

/// Simulated bus: plays back scripted chunks, records writes, and answers our SetCircuit with
/// the transceiver echo followed by the controller's ACK.
struct SimBus {
  clock: FakeClock,
  script: VecDeque<Chunk>,
  replies: VecDeque<Vec<u8>>,
  written: Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
  last_write_len: usize,
}

/// ~1.04 ms per byte at 9600 8N1; rounded to 1 ms.
fn wire_ms(bytes: usize) -> u64 {
  bytes as u64
}

impl Transport for SimBus {
  type Error = ();

  fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, ()> {
    if let Some(reply) = self.replies.pop_front() {
      buf[..reply.len()].copy_from_slice(&reply);
      self.clock.advance(wire_ms(reply.len()));
      return Ok(reply.len());
    }
    match self.script.pop_front() {
      Some(Chunk::Data(mut d)) => {
        let n = d.len().min(buf.len());
        buf[..n].copy_from_slice(&d[..n]);
        if n < d.len() {
          self.script.push_front(Chunk::Data(d.split_off(n)));
        }
        self.clock.advance(wire_ms(n));
        Ok(n)
      }
      Some(Chunk::Gap(ms)) => {
        self.clock.advance(ms);
        Ok(0)
      }
      None => {
        self.clock.advance(timeout_ms.max(1) as u64);
        Ok(0)
      }
    }
  }

  fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
    self.written.borrow_mut().push(bytes.to_vec());
    self.last_write_len = bytes.len();
    if bytes.len() > 7 && bytes[7] == 134 {
      self.replies.push_back(bytes.to_vec()); // echo
      let mut buf = [0u8; 16];
      let n =
        Frame::a5(bytes[4], US, Address::CONTROLLER, 1, &[134]).unwrap().encode(&mut buf).unwrap();
      self.replies.push_back(buf[..n].to_vec());
    }
    Ok(())
  }

  fn flush(&mut self, _timeout_ms: u32) -> Result<bool, ()> {
    self.clock.advance(wire_ms(self.last_write_len));
    Ok(true)
  }
}

#[test]
fn driver_end_to_end_with_sim_bus() {
  let frames = fixture_frames();
  let mut script = VecDeque::new();
  for f in &frames {
    script.push_back(Chunk::Data(f.clone()));
    script.push_back(Chunk::Gap(40));
  }
  let clock = FakeClock::default();
  let written = Rc::new(std::cell::RefCell::new(Vec::new()));
  let bus = SimBus {
    clock: clock.clone(),
    script,
    replies: VecDeque::new(),
    written: written.clone(),
    last_write_len: 0,
  };
  let mut driver = Driver::new(bus, clock.clone(), LinkConfig::default());
  let id = driver.submit(light_on()).unwrap();

  let mut messages: Vec<Message> = Vec::new();
  let mut new_patterns = 0;
  let mut done = None;
  for _ in 0..5000 {
    driver
      .step(|ev| match ev {
        Event::Message(m) => messages.push(m),
        Event::NewPattern(_) => new_patterns += 1,
        Event::CommandDone { id, outcome, .. } => done = Some((id, outcome)),
        Event::FramingError(e) => panic!("framing error {e:?}"),
        Event::TransportStuck => panic!("stuck"),
      })
      .unwrap();
  }

  assert_eq!(done, Some((id, TxOutcome::Acked { attempts: 1 })));
  assert_eq!(written.borrow().len(), 1, "sent exactly once");
  // Capture frames + our echo + the controller's ACK.
  assert_eq!(messages.len(), frames.len() + 2);
  assert!(messages.iter().any(|m| matches!(m, Message::SetCircuit { from, .. } if *from == US)));
  let stats = driver.traffic_stats();
  assert_eq!(stats.malformed, 0);
  assert_eq!(new_patterns as usize, stats.patterns.len());
  assert_eq!(driver.framer_stats().frames_ok as usize, frames.len() + 2);
  assert_eq!(driver.link_stats().acked, 1);
}

//! `pentair-sniff`: decode Pentair RS-485 traffic.
//!
//! ```text
//! pentair-sniff log  pool.log                 # parse "Processing packet [...]" lines
//! pentair-sniff raw  capture.bin              # raw byte stream
//! pentair-sniff live /dev/ttyUSB0             # FT232R + RS-485 transceiver, 9600 8N1
//! pentair-sniff live /dev/ttyUSB0 --record capture.bin   # also save raw bytes (+ capture.bin.times)
//!        --filter src=16,action=2 --hex --stats
//! pentair-sniff log pool.log --emit-fixtures crates/pentair/tests/fixtures/
//! pentair-sniff probe /dev/ttyUSB0             # ask the controller for its circuit config
//! ```

use std::{
  fs,
  io::{self, Read, Write},
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use clap::{Args, Parser, Subcommand};
use pentair::{
  Address, AnyCommand, CircuitConfig, CircuitId, CircuitName, Clock, ControllerStatus, Driver,
  Event, Frame, FrameError, Framer, FramerStats, GetCircuitConfig, GetCustomName, Header,
  LinkConfig, Message, TrafficStats, Transport, TxOutcome, builtin_circuit_name, decode,
  frame::a5_checksum, name_suggests_light,
};

#[derive(Parser)]
#[command(version, about = "Decode Pentair RS-485 traffic")]
struct Cli {
  #[command(subcommand)]
  source: Source,
}

#[derive(Subcommand)]
enum Source {
  /// Parse "Processing packet [...]" lines from a firmware log (e.g. pool.log).
  Log {
    /// Log file.
    file: PathBuf,
    /// Write pool_log_frames.txt and pool_log_stream.bin into this directory.
    #[arg(long, value_name = "DIR")]
    emit_fixtures: Option<PathBuf>,
    #[command(flatten)]
    opts: Opts,
  },
  /// Decode a raw byte stream captured from the bus.
  Raw {
    /// Capture file. If FILE.times exists (written by `live --record`), frames get the
    /// recorded timestamps; otherwise byte offsets.
    file: PathBuf,
    #[command(flatten)]
    opts: Opts,
  },
  /// Listen on a serial port (9600 8N1). Passive: nothing is transmitted.
  Live {
    /// Serial device, e.g. /dev/ttyUSB0.
    device: String,
    /// Save every received byte to FILE (replay with `raw FILE`), and read timestamps to
    /// FILE.times. Both files are overwritten.
    #[arg(long, value_name = "FILE")]
    record: Option<PathBuf>,
    #[command(flatten)]
    opts: Opts,
  },
  /// Ask the controller for its circuit configuration (actions 203/202) and print a table.
  /// **Transmits** read-only requests; nothing is changed on the panel.
  Probe {
    /// Serial device, e.g. /dev/ttyUSB0.
    device: String,
    /// Query circuits 1..=N.
    #[arg(long, default_value_t = 20)]
    max_circuit: u8,
    /// Our source address. Use one no other device on the bus uses (32 = indoor panel).
    #[arg(long, default_value_t = Address::DEFAULT_BRIDGE.0)]
    addr: u8,
    /// Print every decoded message while probing.
    #[arg(long)]
    verbose: bool,
  },
}

#[derive(Args, Clone)]
struct Opts {
  /// Only show frames matching all given fields, e.g. `src=16,action=2` (keys: src, dst, action).
  #[arg(long, value_parser = parse_filter)]
  filter: Option<Filter>,
  /// Also print every frame as hex.
  #[arg(long)]
  hex: bool,
  /// Print framer statistics and a traffic pattern table (at the end; every 60 s in live mode).
  #[arg(long)]
  stats: bool,
}

#[derive(Clone, Default)]
struct Filter {
  src: Option<u8>,
  dst: Option<u8>,
  action: Option<u8>,
}

impl Filter {
  fn matches(&self, h: &Header) -> bool {
    self.src.is_none_or(|v| v == h.src.0)
      && self.dst.is_none_or(|v| v == h.dst.0)
      && self.action.is_none_or(|v| v == h.action)
  }
}

fn parse_filter(s: &str) -> Result<Filter, String> {
  let mut f = Filter::default();
  for part in s.split(',').filter(|p| !p.is_empty()) {
    let (k, v) = part.split_once('=').ok_or_else(|| format!("expected key=value, got '{part}'"))?;
    let v: u8 = v.trim().parse().map_err(|_| format!("invalid number in '{part}'"))?;
    match k.trim() {
      "src" => f.src = Some(v),
      "dst" => f.dst = Some(v),
      "action" => f.action = Some(v),
      other => return Err(format!("unknown filter key '{other}' (use src, dst, action)")),
    }
  }
  Ok(f)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
  match Cli::parse().source {
    Source::Log { file, emit_fixtures, opts } => run_log(&file, emit_fixtures.as_deref(), &opts),
    Source::Raw { file, opts } => run_raw(&file, &opts),
    Source::Live { device, record, opts } => run_live(&device, record.as_deref(), &opts),
    Source::Probe { device, max_circuit, addr, verbose } => {
      run_probe(&device, max_circuit, Address(addr), verbose)
    }
  }
}

/// Prints decoded frames and keeps statistics for the offline modes.
struct Printer {
  opts: Opts,
  traffic: TrafficStats,
}

impl Printer {
  fn new(opts: &Opts) -> Self {
    Printer { opts: opts.clone(), traffic: TrafficStats::default() }
  }

  fn frame(&mut self, ts: &str, frame: Frame) {
    let header = frame.header;
    let raw = frame.clone();
    let msg = decode(frame);
    self.traffic.record(&header, &msg);
    self.print(ts, &header, &raw, &msg);
  }

  fn print(&self, ts: &str, h: &Header, raw: &Frame, msg: &Message) {
    if self.opts.filter.as_ref().is_some_and(|f| !f.matches(h)) {
      return;
    }
    let names = format!("{:?}→{:?}", h.src.device(), h.dst.device());
    let body = match msg {
      Message::Other { frame, reason } => format!("{reason:?}: {frame:?}"),
      m => format!("{m:?}"),
    };
    println!("{ts}  {:>3}→{:<3} {names:<28} act={:<3} {body}", h.src.0, h.dst.0, h.action);
    if self.opts.hex {
      println!("{:>12}{}", "", hex_line(raw));
    }
  }

  fn framing_error(&self, ts: &str, e: FrameError) {
    if self.opts.filter.is_none() {
      println!("{ts}  framing error: {e}");
    }
  }
}

fn hex_line(frame: &Frame) -> String {
  let mut buf = [0u8; 96];
  let n = frame.encode(&mut buf).unwrap_or(0);
  buf[..n].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

fn print_stats(framer: &FramerStats, traffic: &TrafficStats) {
  println!("\n== Framer ==");
  println!(
    "frames_ok={} bad_checksum={} overlength={} runaway={} bytes_skipped={}",
    framer.frames_ok, framer.bad_checksum, framer.overlength, framer.runaway, framer.bytes_skipped
  );
  println!("\n== Decoding ==");
  println!(
    "decoded={} unknown_device={} unknown_action={} malformed={} patterns_overflow={}",
    traffic.decoded,
    traffic.unknown_device,
    traffic.unknown_action,
    traffic.malformed,
    traffic.patterns_overflow
  );
  println!("\n== Traffic patterns ==");
  println!("{:>6}  {:<6} {:>3} → {:<3}  {:<26} action", "count", "kind", "src", "dst", "devices");
  let mut rows: Vec<_> = traffic.patterns.iter().collect();
  rows.sort_by(|a, b| b.1.cmp(a.1).then(a.0.src.0.cmp(&b.0.src.0)));
  for (k, count) in rows {
    let devices = format!("{:?}→{:?}", k.src.device(), k.dst.device());
    let kind = format!("{:?}", k.kind);
    println!("{count:>6}  {kind:<6} {:>3} → {:<3}  {devices:<26} {}", k.src.0, k.dst.0, k.action);
  }
}

// ---------------------------------------------------------------- log mode

/// Rebuilds a full A5 frame from a logged body (`SUB DST SRC ACT LEN payload`, as logged by the
/// old firmware after stripping preamble, `A5` and checksum). Returns `None` if inconsistent.
fn frame_bytes_from_body(body: &[u8]) -> Option<Vec<u8>> {
  if body.len() < 5 || body.len() != 5 + body[4] as usize {
    return None;
  }
  let mut out = vec![0xFF, 0x00, 0xFF, 0xA5];
  out.extend_from_slice(body);
  let chk = a5_checksum(&out[3..]);
  out.extend_from_slice(&chk.to_be_bytes());
  Some(out)
}

/// Extracts `(timestamp, body)` from a "Processing packet [..]" log line.
fn parse_log_line(line: &str) -> Option<(&str, Vec<u8>)> {
  const MARKER: &str = "Processing packet [";
  let start = line.find(MARKER)? + MARKER.len();
  let end = start + line[start..].find(']')?;
  let body: Result<Vec<u8>, _> = line[start..end]
    .split(',')
    .filter(|s| !s.trim().is_empty())
    .map(|s| s.trim().parse::<u8>())
    .collect();
  let ts = line.split_whitespace().next().unwrap_or("");
  Some((ts, body.ok()?))
}

fn run_log(
  file: &Path,
  emit: Option<&Path>,
  opts: &Opts,
) -> Result<(), Box<dyn std::error::Error>> {
  let text = fs::read_to_string(file)?;
  let mut framer: Framer = Framer::new();
  let mut printer = Printer::new(opts);
  let mut stream = Vec::new();
  let mut lines_txt = String::new();
  let mut inconsistent = 0;

  for line in text.lines() {
    let Some((ts, body)) = parse_log_line(line) else { continue };
    let Some(bytes) = frame_bytes_from_body(&body) else {
      inconsistent += 1;
      continue;
    };
    stream.extend_from_slice(&bytes);
    lines_txt.push_str(&bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "));
    lines_txt.push('\n');
    feed_all(&mut framer, &bytes, |r| match r {
      Ok(f) => printer.frame(ts, f),
      Err(e) => printer.framing_error(ts, e),
    });
  }

  if inconsistent > 0 {
    eprintln!("skipped {inconsistent} log line(s) whose LEN byte doesn't match the body");
  }
  if let Some(dir) = emit {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("pool_log_frames.txt"), &lines_txt)?;
    fs::write(dir.join("pool_log_stream.bin"), &stream)?;
    eprintln!(
      "wrote {} frames ({} bytes) to {}",
      lines_txt.lines().count(),
      stream.len(),
      dir.display()
    );
  }
  if opts.stats {
    print_stats(framer.stats(), &printer.traffic);
  }
  Ok(())
}

/// Feeds `bytes` and drains every result.
fn feed_all(framer: &mut Framer, mut bytes: &[u8], mut on: impl FnMut(Result<Frame, FrameError>)) {
  while !bytes.is_empty() {
    let used = framer.feed(bytes);
    bytes = &bytes[used..];
    while let Some(r) = framer.next_frame() {
      on(r);
    }
  }
}

// ---------------------------------------------------------------- raw mode

fn run_raw(file: &Path, opts: &Opts) -> Result<(), Box<dyn std::error::Error>> {
  let mut data = Vec::new();
  fs::File::open(file)?.read_to_end(&mut data)?;
  let mut framer: Framer = Framer::new();
  let mut printer = Printer::new(opts);
  let times_path = times_path(file);
  let chunks: Vec<(String, &[u8])> = match fs::read_to_string(&times_path) {
    Ok(text) => {
      let times = parse_times(&text).map_err(|e| format!("{}: {e}", times_path.display()))?;
      eprintln!("using timestamps from {}", times_path.display());
      timed_chunks(&data, &times)
    }
    Err(_) => data.chunks(64).enumerate().map(|(i, c)| (format!("@{:>7}", i * 64), c)).collect(),
  };
  for (ts, chunk) in chunks {
    feed_all(&mut framer, chunk, |r| match r {
      Ok(f) => printer.frame(&ts, f),
      Err(e) => printer.framing_error(&ts, e),
    });
  }
  if opts.stats {
    print_stats(framer.stats(), &printer.traffic);
  }
  Ok(())
}

/// `capture.bin` → `capture.bin.times`.
fn times_path(file: &Path) -> PathBuf {
  let mut p = file.as_os_str().to_owned();
  p.push(".times");
  PathBuf::from(p)
}

/// Parses a `.times` file: one `<byte offset> <ms since start>` line per read, offsets ascending.
fn parse_times(text: &str) -> Result<Vec<(usize, u64)>, String> {
  let mut out: Vec<(usize, u64)> = Vec::new();
  for (n, line) in text.lines().enumerate() {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    let bad = || format!("line {}: expected '<offset> <ms>', got '{line}'", n + 1);
    let mut it = line.split_whitespace();
    let offset: usize = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let ms: u64 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    if out.last().is_some_and(|&(o, _)| offset < o) {
      return Err(format!("line {}: offsets must not decrease", n + 1));
    }
    out.push((offset, ms));
  }
  Ok(out)
}

/// Splits `data` at the recorded read offsets, labelling each chunk with its timestamp.
/// Bytes before the first entry (or with no entries at all) are labelled by offset.
fn timed_chunks<'a>(data: &'a [u8], times: &[(usize, u64)]) -> Vec<(String, &'a [u8])> {
  let mut out = Vec::new();
  let first = times.first().map_or(data.len(), |&(o, _)| o.min(data.len()));
  if first > 0 {
    out.push(("@      0".to_string(), &data[..first]));
  }
  for (i, &(offset, ms)) in times.iter().enumerate() {
    let start = offset.min(data.len());
    let end = times.get(i + 1).map_or(data.len(), |&(o, _)| o.min(data.len()));
    if end > start {
      out.push((format!("{:>9.3}", ms as f64 / 1000.0), &data[start..end]));
    }
  }
  out
}

// ---------------------------------------------------------------- live mode

/// Tees received bytes to a capture file and their arrival times to a `.times` file.
/// Writes are unbuffered so a Ctrl-C loses nothing (the bus delivers ~1 KB/s at most).
struct Recorder {
  data: fs::File,
  times: fs::File,
  start: Instant,
  offset: u64,
}

impl Recorder {
  fn create(path: &Path, start: Instant) -> io::Result<Self> {
    let data = fs::File::create(path)?;
    let mut times = fs::File::create(times_path(path))?;
    writeln!(times, "# <byte offset> <ms since start> per read; data in {}", path.display())?;
    Ok(Recorder { data, times, start, offset: 0 })
  }

  fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
    writeln!(self.times, "{} {}", self.offset, self.start.elapsed().as_millis())?;
    self.data.write_all(bytes)?;
    self.offset += bytes.len() as u64;
    Ok(())
  }
}

/// [`LinuxTransport`] that optionally records everything it reads.
struct LiveTransport {
  port: LinuxTransport,
  recorder: Option<Recorder>,
}

impl Transport for LiveTransport {
  type Error = io::Error;

  fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    let n = self.port.read(buf, timeout_ms)?;
    if n > 0
      && let Some(r) = self.recorder.as_mut()
    {
      r.record(&buf[..n])?;
    }
    Ok(n)
  }

  fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
    self.port.write(bytes)
  }

  fn flush(&mut self, timeout_ms: u32) -> io::Result<bool> {
    self.port.flush(timeout_ms)
  }
}

/// [`Transport`] over a Linux serial port.
///
/// Notes: set the FTDI latency timer to 1 ms
/// (`echo 1 | sudo tee /sys/bus/usb-serial/devices/ttyUSB0/latency_timer`), otherwise bytes
/// arrive in 16 ms batches. `flush` uses `tcdrain`, which has no timeout; without flow control
/// it returns within one frame time (≤ 90 ms), so `timeout_ms` is ignored.
struct LinuxTransport(Box<dyn serialport::SerialPort>);

impl Transport for LinuxTransport {
  type Error = io::Error;

  fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    self.0.set_timeout(Duration::from_millis(timeout_ms.max(1) as u64))?;
    match self.0.read(buf) {
      Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(0),
      r => r,
    }
  }

  fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
    self.0.write_all(bytes)
  }

  fn flush(&mut self, _timeout_ms: u32) -> io::Result<bool> {
    self.0.flush().map(|_| true)
  }
}

struct StdClock(Instant);

impl Clock for StdClock {
  fn now_ms(&self) -> u64 {
    self.0.elapsed().as_millis() as u64
  }
}

fn open_port(device: &str) -> serialport::Result<LinuxTransport> {
  let port = serialport::new(device, 9600)
    .data_bits(serialport::DataBits::Eight)
    .parity(serialport::Parity::None)
    .stop_bits(serialport::StopBits::One)
    .flow_control(serialport::FlowControl::None)
    .timeout(Duration::from_millis(20))
    .open()?;
  Ok(LinuxTransport(port))
}

fn run_live(
  device: &str,
  record: Option<&Path>,
  opts: &Opts,
) -> Result<(), Box<dyn std::error::Error>> {
  let port = open_port(device)?;
  let start = Instant::now();
  let recorder = match record {
    Some(path) => {
      let r = Recorder::create(path, start)
        .map_err(|e| format!("can't create {}: {e}", path.display()))?;
      eprintln!(
        "recording raw bytes to {} (timestamps in {})",
        path.display(),
        times_path(path).display()
      );
      Some(r)
    }
    None => None,
  };
  let port = LiveTransport { port, recorder };
  eprintln!("listening on {device} (9600 8N1); Ctrl-C to stop");
  // Passive: no commands are submitted, so the driver never transmits.
  let config = LinkConfig { our_addr: Address::DEFAULT_BRIDGE, ..LinkConfig::default() };
  let mut driver = Driver::new(port, StdClock(start), config);
  let printer = Printer::new(opts);
  let mut pending_frame: Option<Frame> = None;
  let mut last_stats = Instant::now();

  loop {
    driver.step(|ev| {
      let ts = format!("{:>9.3}", start.elapsed().as_secs_f64());
      match ev {
        Event::NewPattern(f) => pending_frame = Some(f),
        Event::Message(msg) => {
          let raw = match &msg {
            Message::Other { frame, .. } => Some(frame.clone()),
            _ => pending_frame.take(),
          };
          if let Some(raw) = raw {
            printer.print(&ts, &raw.header, &raw, &msg);
          } else {
            // Typed message whose pattern was already seen: no header available, print as is.
            if printer.opts.filter.is_none() {
              println!("{ts}  {msg:?}");
            }
          }
        }
        Event::FramingError(e) => printer.framing_error(&ts, e),
        Event::TransportStuck => eprintln!("{ts}  transport stuck"),
        Event::CommandDone { .. } => {}
      }
    })?;
    if opts.stats && last_stats.elapsed() >= Duration::from_secs(60) {
      last_stats = Instant::now();
      let framer = *driver.framer_stats();
      print_stats(&framer, driver.traffic_stats());
    }
  }
}

// ---------------------------------------------------------------- probe mode

/// What the probe learned.
#[derive(Default)]
struct ProbeResult {
  status: Option<ControllerStatus>,
  circuits: std::collections::BTreeMap<u8, CircuitConfig>,
  custom_names: std::collections::BTreeMap<u8, String>,
}

impl ProbeResult {
  fn absorb(&mut self, msg: &Message) {
    match msg {
      Message::ControllerStatus(s) => self.status = Some(*s),
      Message::CircuitConfig(c) => {
        self.circuits.insert(c.circuit.0, *c);
      }
      Message::CustomName(n) => {
        self.custom_names.insert(n.slot, n.name.to_string());
      }
      _ => {}
    }
  }

  fn name(&self, name: CircuitName) -> String {
    match name {
      CircuitName::BuiltIn(i) => builtin_circuit_name(i).unwrap_or("?").to_string(),
      CircuitName::Custom(slot) => match self.custom_names.get(&slot) {
        Some(n) => format!("\"{n}\""),
        None => format!("custom #{slot}"),
      },
    }
  }
}

type Probe = Driver<LinuxTransport, StdClock>;

/// Steps the driver until `done` returns true or `timeout` passes. Returns whether `done` fired.
fn step_until(
  driver: &mut Probe,
  result: &mut ProbeResult,
  verbose: bool,
  timeout: Duration,
  mut done: impl FnMut(&Event, &ProbeResult) -> bool,
) -> io::Result<bool> {
  let start = Instant::now();
  let mut finished = false;
  while !finished && start.elapsed() < timeout {
    driver.step(|ev| {
      if let Event::Message(m) = &ev {
        result.absorb(m);
        if verbose {
          eprintln!("  {m:?}");
        }
      }
      if done(&ev, result) {
        finished = true;
      }
    })?;
  }
  Ok(finished)
}

/// Submits `cmd` and waits for its outcome.
fn request(
  driver: &mut Probe,
  result: &mut ProbeResult,
  verbose: bool,
  cmd: AnyCommand,
) -> Result<TxOutcome, Box<dyn std::error::Error>> {
  let id = driver.submit(cmd).map_err(|e| format!("{e}"))?;
  let mut outcome = None;
  // 4 attempts × 1 s, plus slack for bus idle waits.
  step_until(driver, result, verbose, Duration::from_secs(6), |ev, _| match ev {
    Event::CommandDone { id: done, outcome: o, .. } if *done == id => {
      outcome = Some(*o);
      true
    }
    _ => false,
  })?;
  Ok(outcome.unwrap_or(TxOutcome::TimedOut { attempts: 0 }))
}

fn run_probe(
  device: &str,
  max_circuit: u8,
  addr: Address,
  verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
  let port = open_port(device)?;
  let config = LinkConfig { our_addr: addr, ..LinkConfig::default() };
  let mut driver = Driver::new(port, StdClock(Instant::now()), config);
  let mut result = ProbeResult::default();

  eprintln!("waiting for a controller status on {device} …");
  let seen = step_until(&mut driver, &mut result, verbose, Duration::from_secs(10), |_, r| {
    r.status.is_some()
  })?;
  if !seen {
    return Err(
      "no controller status within 10 s: check wiring (A/B, GND) and that the controller is on"
        .into(),
    );
  }
  if result.status.is_some_and(|s| s.mode.service) {
    return Err("panel is in service mode: requests would be rejected; switch it to auto".into());
  }
  eprintln!(
    "controller found (SUB 0x{:02X}); querying circuits 1..={max_circuit} as address {}",
    driver.link().sub(),
    addr.0
  );

  let mut timed_out = Vec::new();
  for id in 1..=max_circuit {
    let cmd = AnyCommand::GetCircuitConfig(GetCircuitConfig { circuit: CircuitId(id) });
    match request(&mut driver, &mut result, verbose, cmd)? {
      TxOutcome::Acked { .. } => eprint!("."),
      _ => {
        eprint!("x");
        timed_out.push(id);
      }
    }
  }
  eprintln!();

  let slots: std::collections::BTreeSet<u8> = result
    .circuits
    .values()
    .filter_map(|c| match c.name {
      CircuitName::Custom(slot) => Some(slot),
      CircuitName::BuiltIn(_) => None,
    })
    .collect();
  for slot in slots {
    let cmd = AnyCommand::GetCustomName(GetCustomName { slot });
    if !matches!(request(&mut driver, &mut result, verbose, cmd)?, TxOutcome::Acked { .. }) {
      eprintln!("custom name slot {slot}: no reply");
    }
  }

  print_probe(&result, &timed_out);
  Ok(())
}

fn print_probe(r: &ProbeResult, timed_out: &[u8]) {
  println!(
    "\n{:>7}  {:<20} {:<6} {:<22} {:>4}",
    "circuit", "function (code)", "freeze", "name (index)", "on"
  );
  for c in r.circuits.values() {
    let function = format!("{:?} ({})", c.function, c.function.code());
    let name = format!("{} ({})", r.name(c.name), c.name.index());
    let on = r.status.map(|s| if s.circuits.is_on(c.circuit) { "on" } else { "" }).unwrap_or("");
    let freeze = if c.freeze { "yes" } else { "" };
    println!("{:>7}  {function:<20} {freeze:<6} {name:<22} {on:>4}", c.circuit.0);
  }
  if !timed_out.is_empty() {
    println!(
      "\nno reply for circuits {timed_out:?} (not defined on this panel, or requests not supported)"
    );
  }

  let lights: Vec<String> = r
    .circuits
    .values()
    .filter(|c| c.is_used() && (c.function.is_light() || name_suggests_light(&r.name(c.name))))
    .map(|c| format!("{} ({})", c.circuit.0, r.name(c.name)))
    .collect();
  if !lights.is_empty() {
    println!("\nlight circuits: {} (the firmware exposes these as HA lights)", lights.join(", "));
  }

  // Sanity check of the built-in name table: default panels name circuit 1 SPA and 6 POOL.
  for (id, want) in [(1u8, 72u8), (6, 61)] {
    if let Some(c) = r.circuits.get(&id)
      && c.name != CircuitName::BuiltIn(want)
    {
      println!(
        "note: circuit {id} has name index {} (expected {want} on a default panel); \
         renamed, or the built-in name table is off",
        c.name.index()
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn log_line() {
    let l =
      "17:17:54 [DEBUG] (7) pentair::pool::protocol: Processing packet [0, 96, 16, 4, 1, 255]";
    let (ts, body) = parse_log_line(l).unwrap();
    assert_eq!(ts, "17:17:54");
    assert_eq!(body, [0, 96, 16, 4, 1, 255]);
    let bytes = frame_bytes_from_body(&body).unwrap();
    assert_eq!(bytes, [0xFF, 0, 0xFF, 0xA5, 0, 96, 16, 4, 1, 255, 0x02, 0x19]);
  }

  #[test]
  fn times_roundtrip() {
    let times = parse_times("# header\n0 10\n3 25\n\n5 1500\n").unwrap();
    assert_eq!(times, [(0, 10), (3, 25), (5, 1500)]);
    let data = [1u8, 2, 3, 4, 5, 6, 7];
    let chunks = timed_chunks(&data, &times);
    let got: Vec<(&str, &[u8])> = chunks.iter().map(|(t, c)| (t.trim(), *c)).collect();
    assert_eq!(got, [("0.010", &[1, 2, 3][..]), ("0.025", &[4, 5]), ("1.500", &[6, 7])]);
    assert!(parse_times("5 1\n3 2\n").is_err());
    assert!(parse_times("x y\n").is_err());
  }

  #[test]
  fn times_shorter_than_data() {
    // Bytes not covered by the first entry are kept; offsets past the end are ignored.
    let data = [1u8, 2, 3, 4];
    let chunks = timed_chunks(&data, &[(2, 7), (9, 8)]);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].1, &[1, 2]);
    assert_eq!(chunks[1].1, &[3, 4]);
    assert_eq!(times_path(Path::new("a/cap.bin")), PathBuf::from("a/cap.bin.times"));
  }

  #[test]
  fn inconsistent_body() {
    assert!(frame_bytes_from_body(&[0, 96, 16, 4, 3, 255]).is_none());
  }

  #[test]
  fn filter() {
    let f = parse_filter("src=16,action=2").unwrap();
    let h = Header {
      kind: pentair::FrameKind::A5,
      sub: 1,
      dst: Address(15),
      src: Address(16),
      action: 2,
    };
    assert!(f.matches(&h));
    assert!(!f.matches(&Header { action: 1, ..h }));
    assert!(parse_filter("foo=1").is_err());
  }
}

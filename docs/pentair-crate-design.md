# `pentair` crate: design and implementation plan

Status: **design decisions made (2026-11-28); ready to implement.** Companion to `docs/pentair-refactor-plan.md`,
which covers the protocol findings, the bus capture analysis and the phases. This document defines the crate's
**public API** (modules, types and traits with their doc comments), its invariants, and how each part is tested.

Decisions are marked **✅ Decision** where they apply and are summarized in §8. Items still to be
*verified on the real bus* (not design choices) are listed there too.

---

## 1. Goals and non-goals

**Goals**
- One place for everything about the Pentair RS-485 protocol: framing, checksums, addresses,
  message decoding, command encoding, ACK and retry handling.
- **Testable on the host** with real captures. No ESP-IDF dependency.
- **No hidden I/O or time.** Bytes go in, frames and events come out, and the caller passes the time in.
  The same code then runs in unit tests, the sniffer tool and the firmware.
- **No heap allocation in the hot path.** Payloads are bounded (≤ 75 bytes), so fixed-capacity buffers are enough.
- Unknown traffic is **data, not an error**. It's counted and exposed, never fatal.

**Non-goals**
- Pretending to be the controller.
- Sending pump-protocol frames directly to a pump (address 96..=111: remote control, speed set).
  The panel is the pump master, and direct commands would fight it.
  **Switching the pump on and off *is* supported**, through the panel: `SetCircuit` on the Pool circuit (6), or on
  feature circuits the panel has tied to pump speeds. The panel then runs the pump with its own interlocks.
- IntelliCenter, ScreenLogic, AquaLink, Hayward or Modbus protocols.
- A full equipment model (schedules, heat settings, pump config…). Only the live state we publish, plus
  circuit discovery (circuit function and name, §10).

---

## 2. Workspace layout

```
esp32-server/
├── Cargo.toml                    # host workspace: members = ["crates/*"], exclude = ["firmware"]
├── rust-toolchain.toml           # host toolchain (stable)
├── docs/, docker-compose.yaml, homeassistant/, mosquitto/, pool.log   # unchanged
├── crates/
│   ├── pentair/                  # this crate: no_std, host-testable
│   │   ├── Cargo.toml
│   │   ├── src/
│   │   │   ├── lib.rs            # re-exports, crate docs
│   │   │   ├── address.rs        # Address, Device
│   │   │   ├── frame.rs          # Frame, Header, Payload, FrameKind, checksums, encode
│   │   │   ├── framer.rs         # Framer (byte stream → frames), FramerStats
│   │   │   ├── message.rs        # Message enum, Decode trait, decode()
│   │   │   ├── status.rs         # ControllerStatus, CircuitSet, Temperature, flags
│   │   │   ├── pump.rs           # PumpStatus
│   │   │   ├── command.rs        # Command trait, SetCircuit, AckMatcher
│   │   │   ├── link.rs           # Link: outbound queue, ACK match, retries
│   │   │   ├── driver.rs         # Transport trait + Driver (glues Framer + Link + I/O)
│   │   │   └── error.rs          # FrameError, DecodeError, LinkError
│   │   └── tests/
│   │       ├── fixtures/
│   │       │   ├── pool_log_frames.txt   # one hex frame per line, from pool.log
│   │       │   └── pool_log_stream.bin   # same frames as a raw byte stream
│   │       ├── framer_fixtures.rs
│   │       ├── decode_fixtures.rs
│   │       └── link_scenarios.rs
│   └── pentair-sniff/            # host CLI (replaces src/bin/parse_log.rs)
│       └── src/main.rs
└── firmware/                     # SEPARATE Cargo workspace for the ESP32-C6
    ├── Cargo.toml                # package pool-controller + empty [workspace] table
    ├── Cargo.lock
    ├── .cargo/config.toml        # moved from root: target riscv32imac-esp-espidf, build-std, runner, MCU
    ├── rust-toolchain.toml       # moved from root: channel = "esp"
    ├── build.rs, sdkconfig.defaults, rustfmt.toml   # moved from root
    └── src/{main.rs, mqtt.rs, bus.rs, pool_state.rs}
```

**✅ Decision 1: the firmware moves into `firmware/`, as its own Cargo workspace.**

Why it must be a *separate* workspace and not a member of the root one: Cargo picks up
`.cargo/config.toml` and the toolchain file **from the directory you run it in**, not per package.
Firmware and host crates in one workspace would force the ESP target, `build-std` and the `esp` toolchain
onto the host crates too (or need the unstable per-package-target feature). With two workspaces:

- `cargo test` / `cargo run -p pentair-sniff` at the repo root build for the host, so no alias is needed.
- `cd firmware && cargo build --release` builds the firmware with its own config, exactly as today.
- The firmware depends on the crate by path:
  `pentair = { path = "../crates/pentair", features = ["std", "log"] }`.

Migration notes:
- The run script (now `scripts/run.sh`) must `cd firmware` before `cargo run`.
- esp-idf-sys keeps its ESP-IDF checkout in `<workspace>/.embuild`. Either move `.embuild/` into `firmware/`,
  or expect the first build to download ESP-IDF again (about 1 GB, several minutes).
- Each workspace has its own `Cargo.lock`. Remove `*.lock` from `.gitignore` and commit both, so builds are reproducible.
- `rustfmt.toml` is copied to the root too, so host crates use the same style (2-space indent).

### 2.1 `crates/pentair/Cargo.toml`

```toml
[package]
name = "pentair"
version = "0.1.0"
edition = "2024"
license = "MIT"

[features]
default = []
std = []          # impl std::error::Error for error types; nothing else

[dependencies]
heapless = "0.8"  # fixed-capacity Vec / Deque, no allocator needed
log = { version = "0.4", default-features = false, optional = true }   # trace logging in Framer/Link

[dev-dependencies]
hex = "0.4"
proptest = "1"
```

`#![no_std]` unless `std` is enabled, and no `alloc`. The firmware enables `std` and `log`.

**✅ Decision 2: `no_std`, no `alloc`, with heapless buffers.** It costs almost nothing (heapless instead of `Vec`),
memory use is bounded and known at compile time, and the crate stays usable on bare-metal `esp-hal` later.
Notes: `heapless::FnvIndexMap` capacities must be powers of two (we use 32), and `std` only adds the
`std::error::Error` impls.

---

## 3. Module APIs

Signatures below are the intended public API, with their doc comments. Private details are noted only where they affect behaviour.

### 3.1 `address.rs`

```rust
/// A raw bus address as it appears in the DST/SRC header bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Address(pub u8);

impl Address {
    /// 0x0F: frames sent to every device (controller status, clock, …).
    pub const BROADCAST: Address = Address(0x0F);
    /// 0x10: the main controller (EasyTouch / IntelliTouch / SunTouch).
    pub const CONTROLLER: Address = Address(0x10);
    /// 0x21 (33): default address for this bridge, same as nodejs-poolController.
    /// 0x20 (32) is the wired indoor panel on this bus. Don't use it.
    pub const DEFAULT_BRIDGE: Address = Address(0x21);

    /// Classifies the address into a device family. See [`Device`].
    pub const fn device(self) -> Device;
}

/// Device family, derived purely from the address range.
///
/// Classification follows nodejs-poolController. Ranges are inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Broadcast,              // 15
    Controller,             // 16
    Remote(u8),             // 32..=35   index 0..=3 (wired panel, wireless, ScreenLogic, bridge)
    Valve,                  // 12
    Pump(u8),               // 96..=111  pump number 1..=16
    Heater(u8),             // 112..=127 heater number 1..=16
    IntelliChem(u8),        // 144..=158 unit 1..=15
    Unknown(u8),            // anything else (17, 18, 19, … are seen on this bus)
}
```

Tests: a table test over every range boundary (11/12/13, 95/96/111/112, 143/144/158/159, and so on).

---

### 3.2 `frame.rs`

```rust
/// Maximum payload length of an A5 frame. Longer LEN bytes indicate a collision.
pub const MAX_A5_PAYLOAD: usize = 75;
/// Maximum payload length of a chlorinator frame before it's treated as a runaway.
pub const MAX_CHLOR_PAYLOAD: usize = 25;
/// The preamble sent before every A5 frame.
pub const A5_PREAMBLE: [u8; 3] = [0xFF, 0x00, 0xFF];

/// Fixed-capacity frame payload.
pub type Payload = heapless::Vec<u8, MAX_A5_PAYLOAD>;

/// Which framing a frame used on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// `FF 00 FF A5 SUB DST SRC ACT LEN payload CHK_HI CHK_LO`
    A5,
    /// `10 02 DST ACT payload CHK 10 03` (IntelliChlor). No SRC or SUB byte.
    Chlorinator,
}

/// The routing part of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: FrameKind,
    /// Header byte 1 of A5 frames. 0x00 for pump, chem and heater traffic. Controller traffic
    /// uses a panel-specific value (0x01 on this bus); see [`crate::link::Link`] for how it's learned.
    /// Always 0 for chlorinator frames.
    pub sub: u8,
    pub dst: Address,
    /// For chlorinator frames this is synthesized: [`Address::CONTROLLER`] if `dst` is the
    /// chlorinator (0x50..=0x5F), otherwise the chlorinator itself.
    pub src: Address,
    pub action: u8,
}

/// A complete, checksum-verified frame.
///
/// Invariant: `payload.len() <= MAX_A5_PAYLOAD` (or `MAX_CHLOR_PAYLOAD` for chlorinator frames).
///
/// Not `Copy`: it carries a 75-byte buffer, so copies should be explicit (`.clone()`).
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: Header,
    pub payload: Payload,
}

/// Hand-written so logs are readable and match the hex in captures and njsPC packet logs:
///
/// ```text
/// A5 sub=01 16→15 act=2 len=29 [0C 1E 20 00 00 00 00 00 00 00 …]
/// CHLOR 16→80 act=17 len=1 [0A]
/// ```
impl core::fmt::Debug for Frame { /* … */ }

impl Frame {
    /// Builds an A5 frame. Fails with [`FrameError::PayloadTooLong`] above 75 bytes.
    pub fn a5(sub: u8, dst: Address, src: Address, action: u8, payload: &[u8]) -> Result<Self, FrameError>;

    /// Serializes the frame, including preamble and checksum, into `out`.
    /// Returns the number of bytes written. `out` must hold at least [`Frame::wire_len`] bytes.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, FrameError>;

    /// Exact number of bytes [`Frame::encode`] writes.
    pub fn wire_len(&self) -> usize;

    /// The device that sent this frame. Shorthand for `self.header.src.device()`.
    pub fn source(&self) -> Device;
}

/// 16-bit checksum of an A5 frame: sum of every byte from `A5` through the last payload byte.
/// `bytes` must start at the `A5` byte.
pub fn a5_checksum(bytes: &[u8]) -> u16;

/// 8-bit chlorinator checksum: sum of `10 02 DST ACT payload` modulo 256.
pub fn chlor_checksum(bytes: &[u8]) -> u8;
```

Tests:
- `encode` → `Framer::feed`/`next_frame` round-trip for random headers and payloads (proptest, 0..=75 bytes).
- The checksum matches a known frame from `pool.log`.
- A 76-byte payload is rejected.

---

### 3.3 `framer.rs`: byte stream → frames

#### Chunks, partial frames and "need more bytes"

The UART delivers arbitrary chunks: a whole frame, part of one, or several frames with the last one
unfinished. The Framer **copies bytes in** with `feed` and **hands results out** with `next_frame`, which
has three outcomes:

| `next_frame()` returns | Meaning |
|---|---|
| `Some(Ok(frame))` | A complete frame with a valid checksum |
| `Some(Err(e))` | Bytes that looked like a frame but weren't (bad checksum, LEN > 75, runaway). Already resynchronised |
| **`None`** | **Need more bytes.** Everything buffered has been processed; an unfinished frame (if any) stays buffered for the next `feed` |

```
read #1: [ P1 | first 10 bytes of P2 ]                 → Ok(P1), None    (10 bytes of P2 kept)
read #2: [ rest of P2 | P3 | P4 | first 3 bytes of P5 ] → Ok(P2), Ok(P3), Ok(P4), None
read #3: [ ] (timeout)                                 → nothing to feed
read #4: [ rest of P5 with a corrupted byte | P6 ]     → Err(BadChecksum), Ok(P6), None
```

One `feed` can produce **several** results, even a single byte: resynchronising after an error re-scans the
buffered bytes, and a real frame can be hiding in them (njsPC documents an A5 frame embedded in a broken
chlorinator frame). That's why results are pulled with `next_frame` until `None`.

Why `feed` + `next_frame` and not an iterator over the caller's slice: with a lazy iterator, a caller
that stops early (`break` after the first frame) would silently lose the rest of the chunk. Here, bytes
are owned by the Framer as soon as `feed` accepts them, so stopping early only delays results.

#### Buffer size

| Quantity | Bytes |
|---|---|
| Largest A5 frame on the wire: preamble 3 + header 6 + payload 75 + checksum 2 | 86 |
| Largest chlorinator frame: `10 02` + 2 + payload 25 + `chk 10 03` | 32 |
| Left in the buffer after draining to `None`: at most one unfinished frame | ≤ 85 |
| One UART read (`Driver`'s `rx_buf`) | 64 |
| **Minimum buffer** | **149** |
| **Default `N`** | **256** |

In the Hunt state, skipped noise is discarded immediately; at most a possible partial start marker
(≤ 3 bytes) is kept. Garbage therefore can't build up, and the 85-byte bound always holds. With `N = 256`,
a full 64-byte read always fits in one `feed` after draining.

```rust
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
/// let mut framer: Framer = Framer::new();
/// let mut rest = &uart_bytes[..];
/// while !rest.is_empty() {
///     let used = framer.feed(rest);
///     rest = &rest[used..];
///     while let Some(result) = framer.next_frame() {      // drain until "need more bytes"
///         match result {
///             Ok(frame) => handle(frame),
///             Err(e) => log::debug!("framing error: {e:?}"), // also counted in framer.stats()
///         }
///     }
/// }
/// ```
pub struct Framer<const N: usize = 256> { /* state, buf: heapless::Vec<u8, N>, scan position, stats */ }

impl<const N: usize> Framer<N> {
    pub const fn new() -> Self;

    /// Copies as many bytes as fit into the internal buffer and returns how many were accepted.
    /// Returns less than `bytes.len()` only if results haven't been drained with
    /// [`Framer::next_frame`]; after draining, at least `N - 85` bytes are free.
    pub fn feed(&mut self, bytes: &[u8]) -> usize;

    /// Processes buffered bytes and returns the next result, or `None` when more bytes are needed.
    /// A partial frame stays buffered across calls.
    pub fn next_frame(&mut self) -> Option<Result<Frame, FrameError>>;

    /// Discards buffered bytes and any partial frame. For example, call it after a long idle gap.
    pub fn reset(&mut self);

    /// Cumulative counters since creation (or since [`FramerStats::take`]).
    pub fn stats(&self) -> &FramerStats;
    pub fn stats_mut(&mut self) -> &mut FramerStats;
}

/// Counters for diagnostics (published to MQTT as `pool/diag`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FramerStats {
    pub frames_ok: u32,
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
    pub fn take(&mut self) -> FramerStats;
}
```

**State machine** (internal, documented here for review):

```
Hunt ──FF 00 FF A5──▶ A5Header(6) ──LEN≤75──▶ A5Payload(LEN) ──▶ A5Checksum(2) ──ok──▶ emit, Hunt
  │                        │ LEN>75                                   │ bad
  │                        └──────── overlength, rewind ◀────────────┘ bad_checksum, rewind
  └──10 02 (00|50..5F)──▶ ChlorPayload ──…CHK 10 03──▶ verify ──▶ emit / bad_checksum, rewind
                               │ >25 bytes
                               └── runaway, rewind
```

"Rewind" means re-scanning the bytes buffered since the start marker, beginning one byte after it.
This mirrors nodejs-poolController's collision handling.

Tests (`tests/framer_fixtures.rs`):

| Test | Input | Expected |
|---|---|---|
| fixture_whole | `pool_log_stream.bin` fed in 64-byte chunks, draining after each | every frame of `pool_log_frames.txt`, in order, 0 errors |
| fixture_chunked | same stream, random chunk sizes 1..=64 (proptest seed) | identical output |
| byte_at_a_time | same stream, 1 byte per `feed`, draining after every byte | identical output |
| partial_feed | `Framer<150>`, 200-byte chunk without draining in between | `feed` accepts < 200; after draining, the rest is accepted; no bytes lost |
| need_more | first half of a frame | `next_frame() == None`; after the second half → `Some(Ok(frame))` |
| bad_checksum_recovers | valid frame with one corrupted byte, then a valid frame | 1 × `BadChecksum`, then the second frame |
| overlength_recovers | `FF 00 FF A5 01 0F 10 02 C8 …` garbage, then a valid frame | `overlength += 1`, then the valid frame |
| embedded_frame | njsPC's real example: an A5 frame inside a broken chlorinator frame | the A5 frame is emitted |
| noise_only | 1 KB of random bytes | no panic; `bytes_skipped` ≈ 1024; 0 frames (or only frames that pass checksum) |

---

### 3.4 `message.rs`: typed decoding

#### Unknown traffic is data, not an error

When a frame reaches `decode`, the [`Framer`] has already verified its checksum. It is a real frame
from a real device; we may just not interpret it. On this bus that's common: actions 109/110 (which
njsPC doesn't understand either), 147, 19/145, the controller ↔ pump loop, and devices at 17/18/19.
So decoding is **infallible**, and anything we don't interpret becomes `Message::Other` with a reason:

| Case | Example | Result | Severity |
|---|---|---|---|
| Unknown device | src = 17 | `Other { reason: UnknownDevice }` | normal |
| Known device, unknown action | controller action 109 | `Other { reason: UnknownAction }` | normal |
| Known message, malformed payload | controller action 2 with 10 bytes | `Other { reason: Malformed(DecodeError) }` | **warning**: panel firmware differs from our assumptions, or a corrupted frame passed the checksum |
| Unknown outbound command | — | impossible: [`AnyCommand`] is a closed enum, and invalid MQTT payloads are rejected in the firmware's `mqtt.rs` | — |

Adding a decoder later (e.g. IntelliChem 147) only moves frames from `Other { UnknownAction }` to a new
variant. No error handling changes anywhere.

```rust
/// A decoded frame. Decoding is keyed by **(source device, action)** because the same action
/// number means different things for different devices (e.g. action 7 from a pump vs. the controller).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// Action 2 from the controller, broadcast about every 2 s.
    ControllerStatus(ControllerStatus),
    /// Action 1 from any device: acknowledges `acked_action` sent by `to`.
    Ack(Ack),
    /// Action 134 sent to the controller by a remote (or by us, echoed back).
    SetCircuit { from: Address, cmd: SetCircuit },
    /// Action 7 *from* a pump (15-byte payload). The controller's 0-byte request is `Other`.
    PumpStatus { pump: u8, status: PumpStatus },
    /// A valid frame that we don't interpret, and why. Kept whole for logging and statistics.
    Other { frame: Frame, reason: OtherReason },
}

/// Why a verified frame was not decoded into a typed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherReason {
    /// The source address is outside every known device range ([`Device::Unknown`]).
    UnknownDevice,
    /// Known device, but no decoder for this action.
    UnknownAction,
    /// A decoder claimed the frame ([`Decode::matches`]) but rejected the payload.
    /// The only reason that deserves a warning.
    Malformed(DecodeError),
}

impl Message {
    /// True for `Other { reason: Malformed(_) }`.
    pub fn is_malformed(&self) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
    pub from: Address,
    pub to: Address,
    pub acked_action: u8,
}

/// Implemented by every message body type that can be parsed from a frame.
///
/// Implementors check `header.src`/`action` themselves via [`Decode::matches`], so [`decode`]
/// can stay a simple dispatch table and each type is unit-testable on its own.
pub trait Decode: Sized {
    /// True if this type is responsible for the frame (source device and action match).
    fn matches(header: &Header) -> bool;
    /// Parses the payload. Only called when `matches` returned true.
    fn decode(frame: &Frame) -> Result<Self, DecodeError>;
}

/// Decodes a verified frame into a [`Message`]. Infallible; see [`OtherReason`].
///
/// Dispatch order: classify `src` → if [`Device::Unknown`], `UnknownDevice`; otherwise try each
/// [`Decode`] type's `matches`; the first match decodes (success, or `Malformed`); no match → `UnknownAction`.
pub fn decode(frame: Frame) -> Message;

/// Counts of everything [`decode`] produced, plus a small table of distinct traffic patterns.
/// Used by the sniffer's `--stats` and published by the firmware to `pool/diag`.
#[derive(Clone, Debug, Default)]
pub struct TrafficStats {
    pub decoded: u32,
    pub unknown_device: u32,
    pub unknown_action: u32,
    pub malformed: u32,
    /// Frames seen per distinct pattern. Holds at most 32 entries; once full, frames of new
    /// patterns are only counted in `patterns_overflow`.
    pub patterns: heapless::FnvIndexMap<TrafficKey, u32, 32>,
    pub patterns_overflow: u32,
}

/// One traffic pattern: who talks to whom with which action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrafficKey { pub kind: FrameKind, pub src: Address, pub dst: Address, pub action: u8 }

impl TrafficStats {
    /// Records one decoded message. `header` is the frame's header, copied before decoding
    /// (`Header` is `Copy`; typed message variants don't carry it). Returns `true` if the pattern
    /// was seen **for the first time**, so the caller can log new patterns once instead of every frame.
    pub fn record(&mut self, header: &Header, msg: &Message) -> bool;
    /// Returns the current counters and resets them (for periodic reporting).
    pub fn take(&mut self) -> TrafficStats;
}
```

`ControllerStatus`, `Ack`, `PumpStatus` and `SetCircuit` implement `Decode`.

Tests:
- Every `pool.log` frame decodes without panicking.
- Pattern table: the expected `(src, dst, action)` set from the capture, and counts matching the refactor plan's §2 table.
- One test per `OtherReason`: src 17 → `UnknownDevice`; controller action 109 → `UnknownAction`; controller action 2 with a
  10-byte payload → `Malformed(TooShort { need: 23, got: 10 })`.
- `TrafficStats::record` returns `true` only for the first frame of each pattern, and overflow is counted after 32 patterns.

---

### 3.5 `status.rs`: controller status (action 2)

```rust
/// A circuit number as used by the panel: 1 = Spa, 6 = Pool on EasyTouch/IntelliTouch.
/// The rest depend on the panel's configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CircuitId(pub u8);

impl CircuitId {
    pub const SPA: CircuitId = CircuitId(1);
    pub const POOL: CircuitId = CircuitId(6);
}

/// Set of circuits that are on, decoded from status payload bytes 2..=6.
/// Bit `id - 1` set means circuit `id` is on. Supports ids 1..=40.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CircuitSet(u64);

impl CircuitSet {
    pub fn is_on(&self, id: CircuitId) -> bool;
    pub fn iter_on(&self) -> impl Iterator<Item = CircuitId>;
    /// Circuits whose state differs between `self` and `other`, for change detection.
    pub fn changed(&self, other: &CircuitSet) -> CircuitSet;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempUnits { Fahrenheit, Celsius }

/// A temperature exactly as reported by the panel, in its configured units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Temperature { pub value: u8, pub units: TempUnits }

/// Mode flags from status byte 9.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelMode {
    /// `0x01`: service mode (panel locally controlled, our commands are ignored).
    pub service: bool,
    /// `0x80`: timeout mode.
    pub timeout: bool,
    /// `0x08`: freeze protection active.
    pub freeze_protection: bool,
}

/// Heater state per body, from status byte 11 (low nibble pool, high nibble spa).
///
/// Values follow njsPC's EasyTouch map (0 off, 1 heater, 2 cooling, 3 solar, 4 heat pump, 5 dual).
/// The generic njsPC map swaps 2 and 3, so verify against the panel display before relying on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeatStatus { Off, Heater, Cooling, Solar, HeatPump, Dual, Other(u8) }

/// Decoded controller status broadcast (A5, src 16, dst 15, action 2, 29 bytes on this panel).
///
/// Byte map (payload offsets), confirmed against nodejs-poolController:
///
/// | Byte | Field |
/// |---|---|
/// | 0, 1 | `hour`, `minute` |
/// | 2..=6 | `circuits` |
/// | 9 | `mode`, `units` (bit 0x04 set = Celsius) |
/// | 10 | `valve` (raw) |
/// | 11 | `pool_heat`, `spa_heat` |
/// | 12 | `delay` (`& 0x3F`) |
/// | 14 | `water` |
/// | 15 | `spa_water` (always decoded; only meaningful on dual-body systems, see Decision 3) |
/// | 18 | `air` |
/// | 19 | `solar` |
/// | 22 | `heat_mode` (raw `& 0x33`, decoding deferred) |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerStatus {
    pub hour: u8,
    pub minute: u8,
    pub circuits: CircuitSet,
    pub mode: PanelMode,
    pub units: TempUnits,
    pub water: Temperature,
    /// Byte 15, always decoded. The firmware decides whether to publish it (single-body systems
    /// report a meaningless value here).
    pub spa_water: Temperature,
    pub air: Temperature,
    pub solar: Temperature,
    pub pool_heat: HeatStatus,
    pub spa_heat: HeatStatus,
    pub heat_mode: u8,
    pub delay: u8,
    pub valve: u8,
}
```

Errors:
- `DecodeError::TooShort { need: 23, got }` if the payload has fewer than 23 bytes (the minimum
  that covers byte 22).
- No error for unknown bits; they're ignored.

Tests:
- Golden test on several `pool.log` status frames. The expected values are written by hand from
  the panel display, or from njsPC's decode of the same capture (see §6).
- A unit test with a synthetic payload for each byte-map row.
- `CircuitSet` bit-boundary tests (ids 1, 8, 9, 40).

**✅ Decision 3: the decoder stays stateless (option b).** Byte 15 (spa water) is only meaningful on
dual-body systems, and the status frame alone doesn't say which kind of system it is. `decode` always
returns it as `spa_water: Temperature` (not `Option`). The firmware has a `PUBLISH_SPA_TEMP: bool` constant
and doesn't announce the spa temperature sensor in Home Assistant unless it's set.

---

### 3.6 `pump.rs`

```rust
/// Pump status reply (A5, src 96..=111, action 7, 15-byte payload).
///
/// Read-only. The controller polls the pump, and we only listen in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PumpStatus {
    /// Byte 0: `0x0A` running, `0x04` stopped (raw kept for unknown values).
    pub command: u8,
    pub mode: u8,           // 1
    pub drive_state: u8,    // 2
    pub watts: u16,         // 3..=4, big-endian
    pub rpm: u16,           // 5..=6, big-endian
    pub flow_gpm: u8,       // 7
    pub ppc: u8,            // 8
    pub error: u8,          // 10
    pub status_bits: u16,   // 11..=12, big-endian
    /// Bytes 13..=14: the pump's clock (hours, minutes), *not* time remaining.
    pub clock: (u8, u8),
}
impl PumpStatus {
    pub fn is_running(&self) -> bool { self.command == 0x0A }
}
```

This replaces today's `PumpStatus`, which misnames bytes 13–14 as "time remaining".

---

### 3.7 `command.rs`: outbound commands

```rust
/// An outbound request to the controller that expects an acknowledgement.
///
/// Implementors describe *what* to send and *how to recognise success*. [`Link`] handles
/// queuing, timing, retries and the bus address.
pub trait Command {
    /// The A5 action byte.
    const ACTION: u8;
    /// Writes the payload.
    fn payload(&self) -> Payload;
    /// Retries after the first attempt. Default 3, same as nodejs-poolController.
    fn retries(&self) -> u8 { 3 }
    /// Time to wait for the ACK before retrying. Default 1000 ms.
    fn timeout_ms(&self) -> u32 { 1000 }
    /// Whether `msg` completes this command. The default accepts
    /// `Ack { from: CONTROLLER, to: our_addr, acked_action: Self::ACTION }`.
    fn is_response(&self, msg: &Message, our_addr: Address) -> bool { /* default above */ }
}

/// Turns a circuit on or off (action 134, payload `[id, 0|1]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetCircuit { pub circuit: CircuitId, pub on: bool }

impl Command for SetCircuit { const ACTION: u8 = 134; /* … */ }

impl SetCircuit {
    /// Applies the shared-body quirk: if Spa is on and Pool is being turned on, the panel ignores
    /// it, so we send "Spa off" instead (same result). Needs the latest status.
    pub fn adjusted_for(self, status: &ControllerStatus) -> SetCircuit;
}

/// Type-erased command stored in the link queue (so the queue can hold different command types).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnyCommand { SetCircuit(SetCircuit) /* future: SetHeat, SetClock */ }
```

**✅ Decision 4: commands are type-erased with the `AnyCommand` enum.** It keeps everything `no_std` and
`Copy`, and new commands are just added as variants (`dyn Command` would need `alloc`, which conflicts with
Decision 2). `Link` dispatches through a small `match` that calls the `Command` trait methods of the inner type.

---

### 3.8 `link.rs`: outbound queue, ACK matching, retries

```rust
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

/// Handle returned by [`Link::submit`], used to correlate results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxId(pub u32);

/// Final result of a submitted command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxOutcome {
    Acked { attempts: u8 },
    /// No matching response after all retries.
    TimedOut { attempts: u8 },
    /// Panel is in service mode; rejected without sending.
    Rejected,
}

/// What the caller should do after [`Link::poll`].
#[derive(Debug, PartialEq, Eq)]
pub enum LinkAction<'a> {
    /// Write these bytes to the UART now.
    Transmit(&'a [u8]),
    /// Nothing to do. Call `poll` again after at most this many ms.
    Wait { max_ms: u32 },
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
pub struct Link { /* config, sub, queue: heapless::Deque<(TxId, AnyCommand), 8>, in_flight, tx_buf, last_activity_ms, outcomes */ }

impl Link {
    pub fn new(config: LinkConfig) -> Self;

    /// Queues a command. Fails with [`LinkError::QueueFull`] if 8 commands are pending.
    pub fn submit(&mut self, cmd: AnyCommand) -> Result<TxId, LinkError>;

    /// Call for **every** decoded message. It:
    /// - records bus activity (for idle detection);
    /// - learns `sub` from controller status frames;
    /// - ignores our own echoed frames (`src == our_addr`);
    /// - completes the in-flight command when its response arrives.
    pub fn on_message(&mut self, msg: &Message, now_ms: u64);

    /// Call when raw bytes were received, even if they didn't complete a frame
    /// (keeps idle detection accurate during long frames).
    pub fn on_rx_activity(&mut self, now_ms: u64);

    /// Advances timers. Returns bytes to transmit, or how long the caller may sleep.
    pub fn poll(&mut self, now_ms: u64) -> LinkAction<'_>;

    /// Call after the bytes from `Transmit` have physically left the UART ([`Transport::flush`]).
    /// The ACK timeout starts here, not when the bytes were queued, because a frame takes
    /// about 14 ms (13 bytes) to 90 ms (86 bytes) on the wire at 9600 baud. It also marks
    /// the bus as busy until `now_ms`, for idle detection and echo filtering.
    pub fn on_tx_complete(&mut self, now_ms: u64);

    /// Drains completed commands.
    pub fn take_outcome(&mut self) -> Option<(TxId, AnyCommand, TxOutcome)>;

    /// Currently used SUB byte (learned or default).
    pub fn sub(&self) -> u8;

    pub fn stats(&self) -> LinkStats;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinkStats { pub sent: u32, pub retries: u32, pub acked: u32, pub timed_out: u32 }
```

Tests (`tests/link_scenarios.rs`, simulated clock):

| Scenario | Expected |
|---|---|
| ACK on first attempt | `Acked { attempts: 1 }` |
| ACK timer starts at TX end | `Transmit` at t=0, `on_tx_complete(90)`, no ACK → retry at t≈1090, not at 1000 |
| ACK after two timeouts | 3 transmissions at t≈0, 1000, 2000 ms, then `Acked { attempts: 3 }` |
| No ACK | 4 transmissions (1 + 3 retries), then `TimedOut { attempts: 4 }` |
| ACK for a different action (e.g. 1 `[109]`) | ignored, still waiting |
| ACK addressed to 32 (the indoor panel) | ignored |
| Our own frame echoed back | not treated as a response; doesn't reset idle detection to "busy" for too long |
| Bus busy | no `Transmit` until 30 ms after the last `on_rx_activity` |
| SUB learning | after a status frame with SUB `0x21`, the encoded command uses `0x21` |
| Service mode in last status | `Rejected` without transmitting |
| Queue full | 9th `submit` → `LinkError::QueueFull` |

---

### 3.9 `driver.rs`: glue for real I/O

```rust
/// Minimal blocking byte transport. Implemented for the ESP UART (firmware), a Linux serial port
/// (`pentair-sniff`) and an in-memory simulated bus (tests). See "Platform implementations" below.
pub trait Transport {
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
/// tests: a fake clock advanced by `SimBus`.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

/// Events produced by the driver for the application.
#[derive(Debug)]
pub enum Event {
    Message(Message),
    CommandDone { id: TxId, cmd: AnyCommand, outcome: TxOutcome },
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
pub struct Driver<T: Transport, C: Clock> { /* transport, clock, framer: Framer<256>, link, rx_buf: [u8; 64] */ }

impl<T: Transport, C: Clock> Driver<T, C> {
    pub fn new(transport: T, clock: C, config: LinkConfig) -> Self;
    /// Submits a command (forwards to [`Link::submit`]).
    pub fn submit(&mut self, cmd: AnyCommand) -> Result<TxId, LinkError>;
    /// Reads (up to `Link::poll`'s `Wait` hint, max 20 ms), decodes, and transmits if due.
    /// Calls `on_event` for every event produced.
    pub fn step(&mut self, on_event: impl FnMut(Event)) -> Result<(), T::Error>;
    pub fn framer_stats(&mut self) -> &mut FramerStats;
    pub fn link_stats(&self) -> LinkStats;
    /// Updated by `step` for every decoded message.
    pub fn traffic_stats(&mut self) -> &mut TrafficStats;
}
```

With this, the firmware's bus thread is roughly:

```rust
let mut driver = Driver::new(UartTransport(uart), EspClock, LinkConfig::default());
loop {
    while let Ok(cmd) = cmd_rx.try_recv() { let _ = driver.submit(cmd); }
    driver.step(|ev| { let _ = event_tx.send(ev); })?;
}
```

Tests: an end-to-end test with a `SimBus` transport that plays back `pool_log_stream.bin` and
injects a controller ACK when it sees our command.

#### Platform implementations

The trait is blocking and has no ESP-specific parts. Only these ~20-line implementations differ per platform;
none of them live in the `pentair` crate, which stays free of OS dependencies.

| | ESP32 (`firmware/src/bus.rs`) | Linux (`crates/pentair-sniff`) | Tests (`crates/pentair/tests`) |
|---|---|---|---|
| Type | `UartTransport(UartDriver)` | `LinuxTransport(Box<dyn serialport::SerialPort>)` | `SimBus` |
| `read` | `UartDriver::read(buf, ticks)`; `ESP_ERR_TIMEOUT` → `Ok(0)` | `set_timeout` + `read`; `ErrorKind::TimedOut` → `Ok(0)` | Next scripted chunk; advances the fake clock |
| `write` | `UartDriver::write`, looping over partial writes | `write_all` (into the kernel TTY buffer) | Records the bytes; can script an ACK reply |
| `flush` | `uart_wait_tx_done` (expected as `UartDriver::wait_tx_done`; confirm when writing `bus.rs`) | `flush()` → `tcdrain()`. It has no timeout, so `timeout_ms` is ignored (≤ 90 ms without flow control); poll `TIOCOUTQ` if a real timeout is ever needed | `Ok(true)`; advances the clock by the frame's wire time |
| `Clock` | `EspClock`: `esp_timer_get_time() / 1000` | `Instant` since start | `FakeClock` |

Platform notes:
- **ESP32 UART RX buffer.** At 9600 baud about 1 byte arrives per ms. Configure the ESP-IDF UART driver's RX
  buffer to **≥ 256 bytes** so that a stall of about 250 ms in the bus thread (Wi-Fi or TLS work) doesn't lose bytes.
  Check esp-idf-hal's default when writing `bus.rs`.
- **FTDI latency timer (FT232R on Linux).** By default the FTDI driver delivers received bytes in batches every **16 ms**,
  which makes idle detection think the bus is quiet when it isn't. Set the timer to 1 ms:
  `echo 1 | sudo tee /sys/bus/usb-serial/devices/ttyUSB0/latency_timer` (or with a udev rule).
- **USB adapters and `flush`.** `tcdrain` returns once the driver has handed the bytes to the USB chip, slightly before the
  last bit is on the wire. That's irrelevant against a 1000 ms ACK timeout.
- **RS-485 direction control.** On the ESP: automatic-direction module, or UART RS-485 half-duplex mode with DE/RE on GPIO21.
  On Linux: most USB-RS485 adapters switch in hardware (the FT232R can drive TXDEN); on a Raspberry Pi UART, use the
  kernel's `TIOCSRS485`. The trait is the same in every case.
- **Async.** Not supported directly. A tokio program would run the `Driver` on a blocking thread (`spawn_blocking`).

---

### 3.10 `error.rs`

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    BadChecksum { expected: u16, got: u16 },
    Overlength { len: u8 },
    Runaway,
    PayloadTooLong,
    BufferTooSmall { need: usize },
}

/// Returned by [`Decode::decode`]. Never surfaces as an `Err` from [`decode`]; it ends up in
/// [`OtherReason::Malformed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    TooShort { need: usize, got: usize },
    InvalidValue { byte: usize, value: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError { QueueFull }
```

All of them implement `core::fmt::Display`, and `std::error::Error` with the `std` feature.

---

## 4. `pentair-sniff` (host tool)

```
pentair-sniff log  pool.log                 # parse "Processing packet [...]" lines (today's format)
pentair-sniff raw  capture.bin              # raw byte stream
pentair-sniff live /dev/ttyUSB0             # FT232R + RS-485 transceiver, 9600 8N1
       --filter src=16,action=2 --hex --stats
```

Output per frame: timestamp, `src→dst`, device names, action, then the decoded `Message`
(`Debug`) or hex for `Other`. `--stats` prints `FramerStats` and a table of `(src, dst, action)` counts
like the one in the refactor plan.

It also generates the fixtures: `pentair-sniff log pool.log --emit-fixtures tests/fixtures/`.

Recording (added later): `live --record capture.bin` saves every received byte, unmodified (noise and
bad checksums included), to `capture.bin`. It also writes one `<byte offset> <ms since start>` line per read to
`capture.bin.times`. Writes are unbuffered, so stopping with Ctrl-C loses nothing. When `raw capture.bin`
finds the `.times` file it shows the recorded timestamps; otherwise it shows byte offsets. The `.bin` file
alone is a valid `raw` input and fixture.

Dependencies (host only): `serialport`, `clap`.

---

## 5. Firmware changes that follow

Paths are relative to `firmware/` (Decision 1).

| File | Change |
|---|---|
| `src/pentair.rs`, `src/pool_worker.rs`, `src/bin/parse_log.rs` | Removed (replaced by the crate, `bus.rs` and `pentair-sniff`) |
| `src/bus.rs` (new) | `UartTransport`, `EspClock`, bus thread running `Driver::step` |
| `src/pool_state.rs` (new) | Holds the last `ControllerStatus` and decides when to publish (on change, or every 60 s) |
| `src/main.rs` | `mpsc` channels: MQTT → bus (`AnyCommand`), bus → MQTT (`Event`). The bus thread never locks the MQTT client |
| `src/mqtt.rs` | Maps `pool/light/set` to `SetCircuit { circuit: LIGHT_CIRCUIT, .. }`; publishes `pool/diag` from the stats; spa temperature only if `PUBLISH_SPA_TEMP` (Decision 3) |

**✅ Decision 5: the pool light is circuit 2** (Aux1), provisionally. It's defined once, in `src/mqtt.rs`:

```rust
/// Panel circuit wired to the pool light. Provisional; verify on the panel (step 9 of §7).
pub const LIGHT_CIRCUIT: CircuitId = CircuitId(2);
```

If verification shows a different id, only this constant changes.

**Logging policy for bus traffic** (in `bus.rs`):

| Event | Level | Frequency |
|---|---|---|
| New traffic pattern (`TrafficStats::record` returned `true`) | `info!` with the frame's hex `Debug` | once per pattern per boot |
| Repeat of a known `Other` pattern | `trace!` | every frame (off by default) |
| `Other { reason: Malformed(_) }` | `warn!` with the frame and the `DecodeError` | every time |
| Framing error (bad checksum, overlength, runaway) | `debug!` | every time; rates go to `pool/diag` |
| Command `TimedOut` / `Rejected` | `warn!` + publish to `pool/command/result` | every time |

**`pool/diag`** (retained JSON, every 60 s, from `take()` on each stats struct):

```json
{"frames_ok":1712,"bad_checksum":3,"overlength":0,"runaway":0,"bytes_skipped":41,
 "decoded":1190,"unknown_device":96,"unknown_action":426,"malformed":0,"patterns":19,
 "tx_sent":2,"tx_retries":0,"tx_acked":2,"tx_timed_out":0}
```

Home Assistant gets diagnostic sensors for `bad_checksum`, `malformed` and `tx_timed_out`. A `malformed`
count above zero is the signal to capture traffic and look at the decoder.

---

## 6. Test strategy summary

| Layer | Kind | Source of truth |
|---|---|---|
| `frame`, `address` | unit + proptest round-trip | spec in §3 |
| `framer` | fixtures + corruption cases + proptest chunking | `pool.log` |
| `status`, `pump` | golden | panel display and njsPC's decode of the same capture |
| `message` (`OtherReason`, `TrafficStats`) | unit + fixture pattern table | `pool.log` pattern counts |
| `link` | scenario tests with a simulated clock | njsPC timing defaults |
| `driver` | end-to-end with `SimBus` | `pool.log` replay |
| firmware | manual on the real bus | acceptance criteria in the refactor plan, phase 4 |

**Commands**
```bash
cargo test                                         # repo root: host workspace (pentair + pentair-sniff)
cargo run -p pentair-sniff -- log pool.log --stats # repo root
cd firmware && cargo build --release               # firmware workspace (ESP target, esp toolchain)
```

**Getting golden values from njsPC (optional):** njsPC writes `logs/packetLog*.log` with the raw packets,
and its dashPanel shows the decoded temperatures and circuits. Recording both while the bus is
live gives fixture/expected-value pairs without us guessing.

---

## 7. Implementation order

| # | Step | Output | Estimate |
|---|---|---|---|
| 1 | Move the firmware into `firmware/` (its own workspace, with `.cargo`, toolchain, `build.rs`, `sdkconfig.defaults`, `.embuild`); create the host workspace with an empty `crates/pentair`; update `.scripts/run.sh` and `.gitignore`; check that the firmware still builds and flashes | Skeleton; firmware unchanged in behaviour | 2–3 h |
| 2 | `address`, `frame`, `error` + unit tests | Encode and checksums | 2 h |
| 3 | `pentair-sniff log --emit-fixtures`, generate the fixtures from `pool.log` | Test data | 2 h |
| 4 | `framer` + fixture and corruption tests | 100 % of `pool.log` frames decoded | 4–6 h |
| 5 | `message` (incl. `OtherReason`, `TrafficStats`), `status`, `pump` + golden tests | Decoded status; sniffer `--stats` pattern table | 4–5 h |
| 6 | `command`, `link` + scenario tests | Retries and ACK matching proven in simulation | 4–6 h |
| 7 | `driver` + `SimBus` end-to-end test | Whole stack proven on the host | 2–3 h |
| 8 | Firmware: `bus.rs`, `pool_state.rs`, channels; delete old modules | Running on the device | 4 h |
| 9 | On-bus validation: light toggles **and circuit 2 really is the light** (Decision 5); ACK on the first or second try; `pool/diag` sane; address 33 never seen from another device | Phase 4 acceptance | 1–2 h |

Step 1 only moves the firmware without changing its behaviour. Steps 2–7 don't touch it, so the device keeps
running the current code until step 8.

---

## 8. Decisions (summary)

| # | Question | Decision | Where |
|---|---|---|---|
| 1 | Workspace layout | Firmware moves into `firmware/` as a **separate** Cargo workspace; host crates in the root workspace | §2 |
| 2 | `no_std` or `std` | `no_std`, no `alloc`, heapless buffers; `std` feature only adds `Error` impls | §2.1 |
| 3 | Dual-body byte 15 | Decoder stays stateless: `spa_water: Temperature` always decoded; firmware's `PUBLISH_SPA_TEMP` decides | §3.5, §5 |
| 4 | Command type erasure | `AnyCommand` enum | §3.7 |
| 5 | Light circuit id | Circuit 2 (Aux1), provisional, as `LIGHT_CIRCUIT` in `firmware/src/mqtt.rs` | §5 |

Design changes made during review (2026-11-28):

| Change | Where |
|---|---|
| `Framer` uses `feed` / `next_frame` (`None` = need more bytes) instead of a lazy iterator; `Framer<const N = 256>` | §3.3 |
| `Transport::flush` added; `write` documented as "queued, not sent"; `Link::on_tx_complete` starts the ACK timer at TX end | §3.8, §3.9 |
| Platform implementations: ESP, Linux (`serialport`), `SimBus`; FTDI latency and UART RX buffer notes | §3.9 |
| Unknown traffic as `Message::Other { reason }`, `TrafficStats`, logging policy, `pool/diag` | §3.4, §5 |
| `Message` derives `Eq`; hex `Debug` for `Frame` | §3.2, §3.4 |

**Still to verify on the real bus** (not design choices; checked in step 9 of §7):

| Item | How |
|---|---|
| Circuit 2 is the pool light | Toggle it from HA, or read the panel's circuit config with njsPC |
| Address 33 is free | `pentair-sniff live --stats` over a full day, including schedule changes |
| Heat status values (EasyTouch map) | Compare `pool_heat` with the panel display while heating |
| RS-485 module DE/RE pins | Check the module: automatic direction, or DE/RE on GPIO21 |

---

## 9. Implementation notes (2026-11-28)

Steps 1–8 of §7 are implemented. Where the design was internally inconsistent or silent, the
implementation resolved it as follows.

**Changes to the specified API**

| Item | Design | Implemented | Why |
|---|---|---|---|
| `Link::on_message` | `(msg, now_ms)` | `(header: &Header, msg, now_ms)` | `ControllerStatus` has no SUB field, so SUB learning needs the header; the header also gives `src` for echo filtering for every variant (same pattern as `TrafficStats::record`) |
| `Event` | 4 variants | + `NewPattern(Frame)`, emitted before the `Message` of a first-seen pattern | The logging policy (§5) needs "first seen" plus the frame's hex `Debug`, which typed messages don't carry |
| `FrameKind` | `Clone, Copy, Debug, PartialEq, Eq` | + `Hash` | Required by `TrafficKey: Hash` |

**Additions** (not in the design, needed by callers or tests): `frame::CHLORINATOR_ADDR` (0x50, the
synthesized `src` of frames sent by the chlorinator) and the `A5_START` / `CHLOR_START` / `CHLOR_END`
constants; `CircuitSet::from_bitmap` and `bits`; `HeatStatus::from_nibble`; `LinkConfig: Default`;
`Link::take_stats` and `Driver::take_link_stats` (for the 60 s `pool/diag` period); `Driver::link`;
`AnyCommand::{action, payload, retries, timeout_ms, is_response}` and `From<SetCircuit>`;
`Framer: Default`.

**Behaviour choices where the design was silent**
- `Ack` decodes action 1 from *any* device (as specified), including the controller's 4-byte
  "set" frames to the pump. Harmless, because `Command::is_response` requires `from == CONTROLLER`
  and `to == our_addr`.
- `SetCircuit` decodes action 134 *to the controller* (`dst == 16`).
- `Link::poll` returns `Wait { max_ms: u32::MAX }` when nothing is pending. If `on_tx_complete` is never
  called, the ACK timeout falls back to the transmit time.
- Our echoed frames (`src == our_addr`) are ignored entirely, including for idle detection.
- Completed outcomes are kept in a 16-entry queue; the oldest is dropped if it isn't drained.
- An unfinished chlorinator candidate (`10 02 50 …`) holds back the frames after it until it either
  terminates or exceeds 25 bytes (then runaway + rewind). On a live bus that's at most ~30 ms.

**Firmware**
- The bus thread forwards only what the MQTT side needs (`Status`, `CommandDone`, `Diag`) rather than every `Event`.
- `adjusted_for` (pool/spa quirk) is applied in the bus thread using the last status it saw.
- `pool/command/result` is published only for `TimedOut` / `Rejected`, as in the logging policy.
- `pool/pump/set` stays disabled, unchanged from before; §5 only maps the light.
- The UART RX buffer is set to 256 bytes explicitly (esp-idf-hal's default on the C6 is also 256).

**Not done** (needs the real bus): step 9 on-bus validation, and confirming the golden status values in
`tests/decode_fixtures.rs` against the panel display. Those values were derived from the capture via the
byte map.

## 10. Addendum: circuit configuration queries (2026-11-28)

Added after the implementation, so the light circuit can be found from the panel instead of guessed.

The controller doesn't broadcast its configuration. A device asks for item *X* by sending action `192 + X`
to the controller, and the controller answers with action *X*. The layouts are taken from nodejs-poolController
and still need to be checked on our panel.

| Request (`config.rs`) | Response | Payload |
|---|---|---|
| `GetCircuitConfig` 203 `[circuit]` | `CircuitConfig` 11 | `[circuit, function \| 0x40 freeze, name index, 0, 0]` |
| `GetCustomName` 202 `[slot]` | `CustomName` 10 | `[slot, 11 ASCII bytes]`, NUL- or space-padded |

- `Message` gains `CircuitConfig`, `CustomName`, and the requests `GetCircuitConfig { from, cmd }` and
  `GetCustomName { from, cmd }` (sent by a remote, or our own echo), the same way `SetCircuit` is handled.
- Both requests implement `Command` and are `AnyCommand` variants. `is_response` matches the reply by circuit or
  slot only. The reply's destination isn't checked, so a reply to the indoor panel's identical query also
  completes ours, which is harmless. They go through the link like any command: 3 retries, 1 s timeout, and
  rejection in service mode. A completed query counts as `acked` in `LinkStats`.
- `CircuitName::{BuiltIn(i), Custom(slot)}`: a name index of 200 or more means custom slot `index − 200`.
  `builtin_circuit_name(i)` holds the panel's built-in table, which is **unverified**. On a default panel,
  circuit 1 should be 72 "SPA" and circuit 6 should be 61 "POOL", and `pentair-sniff probe` prints a note if not.
- `CircuitFunction::is_light()` covers Light, SAm, SAL, Photon Gen, color wheel, IntelliBrite and MagicStream.
- Tools:
  - `pentair-sniff probe <dev>` waits for a status, queries circuits 1..=N and then their custom names, and
    prints a table plus the light circuits found;
  - `pentair-sim` answers both requests from a fixed table (circuits 1–20; circuit 2 is IntelliBrite
    "POOL LIGHT", circuit 5 is custom "GROTTO LT") and honours the `no-ack` and `ack-on-retry` scenarios.
- Verified on the real panel with `pentair-sniff probe`: circuit 1 = SPA (72) and 6 = POOL (61). Unused
  slots come back as `Generic` + "NOT USED" (index 0), not function 19, hence `CircuitConfig::is_used()`.
  Lights are often `Generic` ("YARD LIGHT", "TREE LITES"), hence `name_suggests_light()`.
- The firmware now probes at startup and builds HA entities from the result (`firmware/src/circuits.rs`;
  see `docs/home-assistant-setup.md` §3.4). This replaces `LIGHT_CIRCUIT`, `pool/light/set` and
  `pool/pump/set` with `pool/circuit/<id>/set`. `LIGHT_CIRCUIT` (2) was wrong: circuit 2 is JETS, and the
  pool light is circuit 4.

# Pentair protocol refactor plan

Reference: [nodejs-poolController](https://github.com/tagyoureit/nodejs-poolController) (njsPC), commit `2e7c1ef` (2026-10-22).
Mainly `controller/comms/messages/Messages.ts` (framing), `controller/comms/Comms.ts` (send queue),
`controller/comms/messages/status/EquipmentStateMessage.ts` (controller status), `PumpStateMessage.ts`, and
`controller/boards/EasyTouchBoard.ts` (commands).

> **License:** njsPC is **AGPL-3.0-only**, and this crate is MIT. Use njsPC as a *protocol reference* only.
> Write our own implementation; don't translate its code line by line.

---

## 1. How the protocol works (njsPC findings)

### 1.1 Framing

Two framings share the same RS-485 bus at 9600 8N1:

**Pentair "A5" frames** (controller, remotes, pumps, heaters, IntelliChem, valves)
```
FF 00 FF | A5 SUB DST SRC ACT LEN | payload[LEN] | CHK_HI CHK_LO
preamble |        header (6)      |               | 16-bit big-endian
```
- Checksum = 16-bit sum of **header (starting at 0xA5) + payload**.
- `LEN > 75` means a collision or garbage. njsPC discards the frame and *rewinds*: it resumes the
  search at the byte after `A5`, not after the whole frame.
- `FF 00 FF` followed by something other than `A5` counts as an "unidentified" frame. Skip it.
- `SUB`: `0x00` for pump, chlorinator, heater, IntelliChem and valve traffic. For controller traffic,
  njsPC **learns** it from the controller's status frame (`header[1]` of action 2) and uses it for its own
  outbound broadcast frames. On this bus it is `0x01`.

**Chlorinator frames** (IntelliChlor, no A5 preamble)
```
10 02 | DST ACT | payload... | CHK 10 03
```
- Checksum = (sum of `10 02 DST ACT payload`) mod 256, a single byte.
- Header `10 02` must be followed by `00` or `0x50..0x60`, which cuts down false matches inside A5 payloads.
- More than 25 payload bytes without `10 03` means a runaway frame. Drop it.

### 1.2 Addresses and protocol classification

njsPC classifies A5 frames by address, not by `SUB`:

| Address | Device |
|---|---|
| 15 (0x0F) | Broadcast |
| 16 (0x10) | Main controller (OCP: EasyTouch, IntelliTouch or SunTouch) |
| 32–35 (0x20–0x23) | Remotes, wired indoor panel, ScreenLogic. **njsPC uses 33 as its own address** |
| 12 | IntelliValve |
| 96–111 (0x60–0x6F) | Pumps (pump 1 = 96) |
| 112–127 | Heaters (UltraTemp, ETi) |
| 144–158 | IntelliChem |

### 1.3 Controller status (action 2, controller → broadcast, every ~2 s)

| Payload byte | Meaning |
|---|---|
| 0, 1 | Hour, minute |
| 2..6 | **Circuit bitmap**: bit *j* of byte *i* means circuit id `(i-2)*8 + j + 1` is on |
| 9 | Mode flags: `0x81` service/timeout, `0x04` units (set = °C), `0x08` freeze protection |
| 10 | Valve state |
| 11 | Heat status: low nibble = body 1 (pool), high nibble = body 2 (spa) |
| 12 | Delay (`& 0x3F`) |
| 14 | Water sensor 1 (pool) |
| 15 | Water sensor 2 (spa, dual-body systems) |
| 17 | Solar sensor 2 |
| 18 | **Air** |
| 19 | Solar sensor 1 |
| 22 | Heat mode (`& 0x33`) |

On EasyTouch/IntelliTouch, circuit 1 = Spa and 6 = Pool, and the rest depend on the panel's configuration.
Treat circuits as **numeric ids**, not a fixed enum.

### 1.4 Commands and ACKs

- **Set circuit:** action `134` (0x86), payload `[circuit_id, 0|1]`, from our address to `16`.
- **ACK:** action `1` from `16`, payload `[134]` (the action being acknowledged). njsPC matches on the action.
  We should also check `src == 16`, `dst == our address` and `payload[0] == 134`.
- njsPC defaults: **1000 ms** response timeout, **3 retries** for circuit changes, and **30 ms** between frames.
  It doesn't wait for the bus to go idle by default (`idleBeforeTxMs = 0`); it relies on retries to recover
  from collisions.
- **Pool/spa quirk:** on shared-body systems, if spa (1) is on and you ask for pool (6) on, the panel
  ignores it. njsPC sends "spa off" instead.

### 1.5 Pumps

The controller is the **pump master**. It sends remote-control (4), mode (6), set (1) and status (7) to
address 96, and the pump replies. We should **only listen** to the pump: the status reply (action 7, `src` 96..111,
15 bytes) carries command, mode, drive state, watts (BE u16 at bytes 3..4), rpm (BE u16 at bytes 5..6), flow (7),
ppc (8), error (10), status bits (11..12) and pump clock (13..14). Sending pump commands ourselves would
fight the panel.

---

## 2. What is on this bus (from `pool.log`)

| Count | SUB | DST → SRC | Action | Meaning |
|---|---|---|---|---|
| 96 | 1 | 15 ← 16 | 2 (len 29) | Controller status |
| 48 | 1 | 15 ← 16 | 109 (len 10) | Unknown (njsPC doesn't handle it either) |
| 48 | 1 | 16 ← 17 | 1 | ACK from a device at 17 (unknown) |
| 18 | 1 | 15 ← 16 | 147 (len 42) | IntelliChem status via controller |
| 18 | 1 | 16 ← 32 | 19 | Requests from the **wired indoor panel (32)** |
| 17 | 0 | 144 ← 16 | 210 | Controller polling IntelliChem; **no reply seen** |
| 5 each | 0 | 96 ↔ 16 | 4, 6, 1, 7 | Controller ↔ **pump 1** control loop |
| 3 | 1 | 16 ← 32 / 32 ← 16 | 145, 1 | Schedule traffic with the indoor panel |
| 1 | 1 | 18/19 ← 16 | 110 | Unknown |

What this means:
- `SUB = 0x01` here. Learn it from status anyway, as njsPC does.
- Address **32 is taken** (the indoor panel), and so are 17, 18 and 19. The current code uses **0x48 (72)**.
  Make our address configurable and default it to **33**, as njsPC does, after checking that 33 never appears in captures.
- No chlorinator `10 02` frames appear in this capture, so chlorinator support can wait.

---

## 3. Problems in the current Rust implementation

1. **Decoding is broken.** `pool_worker::read_packet` strips `A5` and the checksum, but `PentairMessage::decode`
   searches for `A5` and checks the checksum again. Almost every frame is discarded.
2. **Framing and checksums are in four places** (`read_packet`, `decode`, `encode_pentair_packet`, `parse_log`), and `HEADER` is defined twice.
3. **No resync logic.** A collision or a bad length just fails, with no rewind to the byte after `A5`, and there is no `LEN ≤ 75` guard.
4. **The ACK check is too loose.** Any action-1 frame counts as the ACK, even one from the pump.
5. **Status decoding is hard-coded**: a fixed Spa/Aux/Feature layout, and only byte 2 plus one bit of byte 3. It has no units, freeze, heat or delay fields.
6. **Messages are decoded by action only.** Action 1 or 7 from a pump and from the controller mean different things.
7. **Our address (0x48) is hard-coded**, and so is the sub byte.
8. **The UART is read one byte per 50 ms timeout, and the worker holds the MQTT mutex while publishing.** A slow broker stalls bus reads.
9. **Encoders for controller-only messages** (status, clock, pump status) are in production code but are only useful as test fixtures.
10. **The tests don't compile**, and the protocol code can't run on the host because it lives in the ESP-target crate.

---

## 4. Target design

```
UART chunk reads ─▶ Framer ─▶ Frame ─▶ classify + decode ─▶ Event ─┬─▶ PoolState (on change) ─▶ MQTT thread
                       ▲                                           └─▶ Transactions (ACK match)
                       │                                                     │
            UART write ◀───── encode ◀── Outbound queue ◀── commands from MQTT
```

### 4.1 Crate layout

Split into a Cargo workspace so the protocol code builds and tests on the host:

```
crates/pentair/          # pure Rust, no ESP deps, std (works on esp-idf and on the host)
  src/frame.rs           # Frame, FrameKind {A5, Chlor}, encode(), checksums: the only place for them
  src/framer.rs          # incremental byte-stream parser (state machine + rewind)
  src/address.rs         # address constants and Device classification
  src/message.rs         # typed decoding: Message enum keyed by (device, action)
  src/status.rs          # ControllerStatus { circuits: u64, temps, flags, ... }
  src/command.rs         # SetCircuit builder and expected-ACK matcher
  src/link.rs            # outbound queue + waiting transaction, time passed in (testable)
  tests/fixtures/*.bin   # real captures from pool.log
crates/pentair-sniff/    # host tool: read pool.log or a live FT232R tty, print decoded frames (replaces src/bin/parse_log.rs)
firmware/ (current crate)
  src/bus.rs             # UART thread: chunked reads → Framer → Link; writes
  src/pool_state.rs      # current snapshot and change detection
  src/mqtt.rs            # unchanged module; consumes events from a channel
```

### 4.2 Key types

```rust
pub struct Frame { pub kind: FrameKind, pub sub: u8, pub dst: u8, pub src: u8, pub action: u8, pub payload: Vec<u8> }

pub struct Framer { /* state: Hunt | Header | Payload | Checksum | ChlorPayload ... ; buf */ }
impl Framer {
    /// Push received bytes; yields complete frames or framing errors (bad checksum, overlength).
    pub fn push<'a>(&'a mut self, bytes: &'a [u8]) -> impl Iterator<Item = Result<Frame, FrameError>> + 'a;
    pub fn stats(&self) -> FramerStats; // ok, bad_checksum, overlength, bytes_skipped
}

pub enum Device { Broadcast, Controller, Remote(u8), Pump(u8), Heater(u8), IntelliChem(u8), Valve, Chlorinator, Unknown(u8) }

pub enum Message {
    ControllerStatus(ControllerStatus),     // A5 action 2 from 16
    Ack { from: Device, to: u8, acked_action: u8 },
    SetCircuit { from: Device, circuit: u8, on: bool },   // also observe remotes' commands
    PumpStatus { pump: u8, status: PumpStatus },          // action 7 from 96..111
    Unknown(Frame),                                       // logged, counted, otherwise ignored
}

pub struct ControllerStatus {
    pub hour: u8, pub minute: u8,
    pub circuits: u64,               // bit (id-1)
    pub units: TempUnits, pub freeze: bool, pub service_mode: bool,
    pub water_temp: u8, pub spa_temp: Option<u8>, pub air_temp: u8, pub solar_temp: u8,
    pub heat_status: u8, pub heat_mode: u8, pub delay: u8, pub valve: u8,
    pub sub: u8,                     // learned header[1]
}
impl ControllerStatus { pub fn is_on(&self, circuit: u8) -> bool { ... } }

pub struct Link { our_addr: u8, sub: u8, queue: VecDeque<Outbound>, waiting: Option<Waiting>, last_activity_ms: u64 }
impl Link {
    pub fn on_frame(&mut self, f: &Frame, now_ms: u64) -> Option<TxResult>;   // ACK matching, learn sub
    pub fn poll(&mut self, now_ms: u64, bus_idle: bool) -> LinkAction;       // Send(bytes) | Done(TxResult) | Nothing
}
```

---

## 5. Phases

Each phase can be merged on its own and ends with something verifiable.

### Phase 0: groundwork (½ day)
- Create the workspace: move `pentair.rs` to `crates/pentair`, and the firmware depends on it.
- `cargo test -p pentair` runs on the host (put the target override in the workspace or a `.cargo` alias).
- Turn `pool.log` into fixtures: `tests/fixtures/pool_log_frames.txt` (one hex frame per line) and a raw `.bin` stream.
- Delete or fix the broken tests.

**Done when:** `cargo test -p pentair` passes on the host, and the firmware still builds.

### Phase 1: Framer (1 day)
- A5 framing with `LEN ≤ 75`, a 16-bit checksum, rewinding to the byte after `A5` on errors, and skipping "unidentified" `FF 00 FF xx` frames.
- Chlorinator framing (`10 02` with a valid next byte, `10 03` terminator, 8-bit checksum, 25-byte cap).
- A single `frame::encode`, used by both TX and the tests.
- Tests:
  - every frame in `pool.log` parses, whether fed byte by byte or in random chunk sizes;
  - a truncated frame followed by a valid one;
  - a corrupted checksum (counted, and the next frame still parses);
  - `LEN = 200` garbage;
  - an A5 frame embedded in a broken chlorinator frame (njsPC has a real example of this);
  - encode → push round-trips.

**Done when:** 100 % of the `pool.log` frames decode and every corruption test recovers on the next frame.

### Phase 2: message decoding (1 day)
- `classify(src, dst) -> Device` and `decode(frame) -> Message` keyed by **(device, action)**.
- `ControllerStatus` uses the generic circuit bitmap (bytes 2..6), the full byte map from §1.3, and the units flag.
- `PumpStatus` only for action 7 from a pump address with `len == 15`.
- Golden tests: decode the `pool.log` status frames and check temperatures, circuits and units against what the panel showed. Optionally cross-check with njsPC (below).

**Done when:** the sniffer prints decoded status, pump and ACK frames for the whole log, and unknown actions are listed rather than errors.

### Phase 3: link layer (1 day)
- Outbound queue with **one** transaction in flight.
- ACK match on `src == 16 && dst == our_addr && action == 1 && payload[0] == 134`.
- Timeout 1000 ms and 3 retries, as in njsPC.
- Send only when the bus has been idle for ≥ 30 ms since the last RX/TX byte.
- `our_addr` is configurable (default 33). `sub` is learned from status, with fallback `0x01`.
- The pool/spa quirk in `command::set_circuit`.
- Tests with a fake clock: ACK on the first try, ACK after retries, timeout → `Failed`, an ACK for a different action is ignored, an ACK addressed to 32 (the indoor panel) is ignored.

**Done when:** the link tests pass and the sniffer can replay a command/ACK pair from a capture.

### Phase 4: firmware integration (1 day)
- `bus.rs` replaces `pool_worker.rs`:
  - read chunks (`uart.read(&mut [u8; 64], 2 ticks)`), feed the Framer, then `Link::on_frame` and `Link::poll`;
  - use RS-485 half-duplex mode if the transceiver has DE/RE (GPIO21);
  - our own TX bytes echo back on RX, so drop frames whose `src == our_addr`.
- The bus thread sends `Event`s over an `mpsc` channel to the MQTT thread and never touches the MQTT mutex.
- `PoolState` publishes `pool/state` **on change**, plus every 60 s as a heartbeat.
- Command results:
  - log every command's outcome;
  - publish failures to `pool/command/result` (or an HA event entity).
- Diagnostics: `pool/diag` with framer stats (ok, bad checksum, overlength, skipped bytes) and TX retries/failures, shown as HA diagnostic sensors.

**Done when:** on the real bus, the pool light toggles from HA, the ACK arrives on the first or second try, `pool/state` follows within about 2 s, and the bad-checksum rate stays below 1 %.

### Phase 5: feature completeness (as needed)
- Re-enable **pump/pool (circuit 6)** control.
- Expose more circuits in HA discovery (spa, aux 2/3, features), based on which bits actually toggle on this panel.
- Publish air, solar and spa temperatures, plus heat status and freeze protection, as HA sensors.
- Optional:
  - heat setpoint/mode (njsPC: action 136);
  - clock sync (action 133);
  - IntelliChem status (147) **if** IntelliChem is actually installed (the log shows polls with no reply);
  - passive chlorinator decode.

---

## 6. Recommended discovery step: run njsPC once on a PC

You already have an **FT232R USB-serial adapter**. Wire it to an RS-485 transceiver, connect it to the bus in
parallel with the ESP, and run njsPC (`docker compose up` from its repo) for a few minutes.
It will:
- identify the panel model and firmware (EasyTouch vs IntelliTouch matters for circuit ids and features);
- read the **circuit names and ids** configured on the panel, so we know which id is the light;
- produce packet logs (`logs/packetLog*.log`) to use as more test fixtures, with njsPC's decoded values as the expected output.

This takes guesswork out of phases 2 and 5. njsPC only reads the bus unless you press buttons in its UI.

---

## 7. Out of scope

- **Pretending to be the controller** (sending status, clock or pump frames). Keep those encoders only as test helpers.
- **Sending pump-protocol frames directly to pumps** (address 96+). The panel is the pump master, so we'd conflict with it.
  Turning the pump on and off through the panel (`SetCircuit` on Pool circuit 6, or speed feature circuits) **is** in scope (phase 5).
- IntelliCenter, ScreenLogic, AquaLink, Hayward and Regal/Neptune Modbus protocols (njsPC supports them; this bus doesn't need them).

## 8. Open questions

1. Panel model and firmware (from njsPC or the panel menu)?
2. Which circuit id is the pool light? The code assumes Aux1 = 2; confirm it in the panel config.
3. Does the RS-485 module have DE/RE pins (half-duplex mode on GPIO21) or automatic direction control?
4. Is address 33 free? It doesn't appear in `pool.log`, but check a longer capture covering a full day of schedules.

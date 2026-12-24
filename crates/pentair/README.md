# pentair

[![crates.io](https://img.shields.io/crates/v/pentair.svg)](https://crates.io/crates/pentair)
[![docs.rs](https://docs.rs/pentair/badge.svg)](https://docs.rs/pentair)

An unofficial, `no_std` implementation of the Pentair RS-485 protocol for **EasyTouch**,
**IntelliTouch** and **SunTouch** pool and spa panels. It handles framing, decoding, commands with
ACK matching and retries, and reading the panel's configuration.

The crate does no I/O and needs no allocator. You provide the bytes and a millisecond clock, so the
same code runs on a microcontroller, on a Linux box with a USB-RS485 adapter and in unit tests.

> Not affiliated with or endorsed by Pentair. "Pentair", "EasyTouch", "IntelliTouch" and
> "IntelliBrite" are trademarks of their owners. Writing to the bus controls real pumps, heaters
> and valves, so test carefully.

## What it does

```text
UART bytes ─▶ Framer ─▶ Frame ─▶ decode ─▶ Message ─┬─▶ your application
                                                    └─▶ Link (ACK matching, retries)
                    UART ◀── Frame::encode ◀── Link ◀── Command (SetCircuit, …)
```

- **Framing:** finds `FF 00 FF A5` frames in a noisy byte stream, checks the checksum, and resyncs
  after garbage. Chlorinator (`10 02`) frames are recognised too.
- **Decoding** into typed messages:
  - controller status: time, circuits on, water/air/solar temperatures, heat, valves, service mode;
  - pump status;
  - ACKs;
  - circuit commands;
  - circuit configuration and custom names;
  - the panel's date and time, and requests to read or set it.

  Anything unknown becomes `Message::Other` with a reason. It is never an error.
- **Commands:**
  - `SetCircuit` turns a circuit on or off.
  - `GetCircuitConfig` and `GetCustomName` read the panel's circuit list: function such as Light or
    IntelliBrite, and names such as "POOL LIGHT".
  - `GetDateTime` reads the panel's date and time. `SetDateTime` sets them; build it with
    `DateTime::new`, which checks the date and fills in the day of week.
  - The `Link` layer waits for a quiet bus, transmits, matches the reply, retries on timeout, and
    refuses commands while the panel is in service mode.
- **`Driver`** connects everything to your `Transport` (read, write, flush) and `Clock`. You call
  `step()` in a loop and receive `Event`s.
- **Built-in names:** the panel's table of built-in circuit names, plus a helper that guesses which
  circuits are lights.

## Usage

```toml
[dependencies]
pentair = "0.1"
```

### Decode bytes from the bus

```rust
use pentair::{Framer, Message, decode};

// A real controller status broadcast.
let bytes = [
    0xFF, 0x00, 0xFF, 0xA5, 0x01, 0x0F, 0x10, 0x02, 0x1D, 0x0A, 0x13, 0x64, 0x04, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x60, 0x43, 0x00, 0x74, 0x00, 0x48, 0x48, 0x20, 0x33, 0x39, 0x33, 0x00,
    0x00, 0x07, 0x04, 0x00, 0x74, 0x1F, 0x01, 0x02, 0x04, 0x70,
];

let mut framer: Framer = Framer::new();
framer.feed(&bytes);
while let Some(frame) = framer.next_frame() {
    let Ok(frame) = frame else { continue }; // framing errors are also counted in stats
    if let Message::ControllerStatus(s) = decode(frame) {
        let on: Vec<u8> = s.circuits.iter_on().map(|c| c.0).collect();
        println!("{:02}:{:02} water {}° circuits on {:?}", s.hour, s.minute, s.water.value, on);
        assert_eq!((s.hour, s.minute), (10, 19));
    }
}
```

### Drive a real bus

Implement `Transport` for your UART or serial port, and `Clock` for a monotonic millisecond
counter:

```rust,no_run
use pentair::{
    AnyCommand, CircuitId, Clock, Driver, Event, LinkConfig, Message, SetCircuit, Transport,
};

struct Uart; // your serial port
impl Transport for Uart {
    type Error = std::io::Error;
    fn read(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, Self::Error> {
        todo!("read what is available, waiting at most timeout_ms; Ok(0) on timeout")
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        todo!("queue bytes for transmission")
    }
    fn flush(&mut self, timeout_ms: u32) -> Result<bool, Self::Error> {
        todo!("wait until the last byte has left the UART; Ok(false) on timeout")
    }
}

struct SysClock(std::time::Instant);
impl Clock for SysClock {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

let mut driver = Driver::new(Uart, SysClock(std::time::Instant::now()), LinkConfig::default());

// Turn circuit 6 (Pool) on. The result arrives later as Event::CommandDone.
driver.submit(AnyCommand::from(SetCircuit { circuit: CircuitId::POOL, on: true })).unwrap();

loop {
    driver
        .step(|event| match event {
            Event::Message(Message::ControllerStatus(s)) => {
                println!("water {}°, pool on: {}", s.water.value, s.circuits.is_on(CircuitId::POOL));
            }
            Event::CommandDone { cmd, outcome, .. } => println!("{cmd:?}: {outcome:?}"),
            _ => {}
        })
        .unwrap();
}
```

`LinkConfig::default()` puts the bridge at address `0x21`, which is how third-party adapters
usually appear to the panel.

## Features

| Feature | Effect |
|---|---|
| `std` | Implements `std::error::Error` for the error types. Nothing else changes. |
| `log` | Trace logging in `Framer` and `Link` through the `log` crate. |

Without features the crate is `#![no_std]` with no `alloc`. All buffers have fixed sizes
(payloads are at most 75 bytes).

## Tested with

I (Max Gubin)  tested it only with my pool:

- An EasyTouch panel with a shared pool/spa body, IntelliFlo pump, IntelliChlor and IntelliBrite
  lights. The tests use captures of real bus traffic.
- An ESP32-C6 with an RS-485 transceiver, running the firmware from the project below.

Other panels and firmware versions use the same frame format, but some messages may decode as
`Message::Other` until they are added.

## Project

This crate is part of [pool-rust-mqtt](https://github.com/MaxGubin/pool-rust-mqtt), a complete pool
controller bridge. It includes ESP32-C6 firmware that publishes the panel to Home Assistant over
MQTT, a bus sniffer and recorder (`pentair-sniff`), and a panel simulator for testing without
hardware.

## Versions

* 0.1.2 - Add GetDateTime and SetDateTime
* 0.1.1 - requesting configuration, stabilization, works well for my pool
* 0.1.0 - Initial version

## License

MIT

## AI

The crate was developed using Claude but all files went through human review.

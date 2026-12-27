//! Status LED: the WS2812 RGB LED on GPIO8.
//!
//! | Colour | Meaning |
//! |---|---|
//! | Red | Error: Wi-Fi down, MQTT disconnected, no controller status for 10 s, the controller answers none of our requests (we can't transmit), or a command failed or was refused in the last 10 s |
//! | Blue | Executing a command (a circuit command or a Pool/Spa change in progress, shown for at least 1 s), or downloading a firmware update |
//! | Green | Everything OK |
//! | Purple | Setup mode (setup_portal.rs), or BOOT was held long enough: let go to enter it |
//!
//! Purple wins over everything, red over blue, blue over green. Other threads only flip atomics through the functions
//! below; a small thread owns the RMT channel and repaints the LED every 100 ms.

use std::{
  sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
  time::Duration,
};

use esp_idf_svc::{
  hal::{
    gpio::OutputPin,
    rmt::{
      PinState, Symbol, TxChannelDriver,
      config::{TransmitConfig, TxChannelConfig},
      encoder::CopyEncoder,
    },
    units::Hertz,
  },
  sys::EspError,
};
use log::*;
use pentair::Clock;

use crate::bus::EspClock;

/// No controller status for this long counts as a bus error (status comes every ~2 s).
const BUS_TIMEOUT_MS: u32 = 10_000;
/// How long a failed command keeps the LED red.
const ERROR_HOLD_MS: u32 = 10_000;
/// Minimum time blue is shown, so a command acknowledged in 50 ms is still visible.
const BUSY_MIN_MS: u32 = 1_000;
/// Channel level 0..=255. WS2812s are very bright; 24 is plenty indoors.
const BRIGHTNESS: u8 = 24;
/// Full repaint even without a change, in case the LED glitched.
const REFRESH_MS: u32 = 5_000;

// Times are 32-bit milliseconds (the C6 has no 64-bit atomics); they wrap after ~49 days, so
// they're only compared through `elapsed` / `before`, which handle the wrap.
static WIFI_OK: AtomicBool = AtomicBool::new(false);
static MQTT_OK: AtomicBool = AtomicBool::new(false);
static BUS_SEEN: AtomicBool = AtomicBool::new(false);
static LAST_BUS_STATUS_MS: AtomicU32 = AtomicU32::new(0);
static BUS_TX_FAILED: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static UPDATING: AtomicBool = AtomicBool::new(false);
static SETUP: AtomicBool = AtomicBool::new(false);
static BUSY_HOLD_UNTIL_MS: AtomicU32 = AtomicU32::new(0);
static ERROR_UNTIL_MS: AtomicU32 = AtomicU32::new(0);

fn now_ms() -> u32 {
  EspClock.now_ms() as u32
}

/// Milliseconds from `since` to `now`, across a wrap.
fn elapsed(now: u32, since: u32) -> u32 {
  now.wrapping_sub(since)
}

/// True if `now` is before `deadline` (deadlines are always < 2^31 ms ahead).
fn before(now: u32, deadline: u32) -> bool {
  (deadline.wrapping_sub(now) as i32) > 0
}

/// Wi-Fi connection state.
pub fn set_wifi(ok: bool) {
  WIFI_OK.store(ok, Relaxed);
}

/// The controller is in setup mode, or about to restart into it.
pub fn set_setup() {
  SETUP.store(true, Relaxed);
}

/// MQTT connection state.
pub fn set_mqtt(ok: bool) {
  MQTT_OK.store(ok, Relaxed);
}

/// A controller status broadcast was received.
pub fn bus_status_received() {
  LAST_BUS_STATUS_MS.store(now_ms(), Relaxed);
  BUS_SEEN.store(true, Relaxed);
}

/// Whether our requests go unanswered: the controller is heard but nothing we send is acknowledged,
/// which usually means the RS-485 transmit path (DI, DE/RE, the module) is broken.
pub fn set_bus_tx_failed(failed: bool) {
  BUS_TX_FAILED.store(failed, Relaxed);
}

/// What is wrong with the link to the Pentair panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelError {
  /// No status broadcast for [`BUS_TIMEOUT_MS`], or none yet.
  NoStatus,
  /// The panel is heard but answers none of our requests; see [`set_bus_tx_failed`].
  NoReplies,
}

/// The current problem with the link to the panel. Also published over MQTT (panel_status.rs).
pub fn panel_error() -> Option<PanelError> {
  // The time of the last status is read before the clock: the bus thread may update it meanwhile,
  // and a "last status" later than "now" would look like a huge wrapped age.
  let last_status = LAST_BUS_STATUS_MS.load(Relaxed);
  if !BUS_SEEN.load(Relaxed) || elapsed(now_ms(), last_status) > BUS_TIMEOUT_MS {
    Some(PanelError::NoStatus)
  } else if BUS_TX_FAILED.load(Relaxed) {
    Some(PanelError::NoReplies)
  } else {
    None
  }
}

/// Whether MQTT is connected.
pub fn mqtt_connected() -> bool {
  MQTT_OK.load(Relaxed)
}

/// Whether a firmware update is downloading (shown like a command in progress).
pub fn set_updating(updating: bool) {
  UPDATING.store(updating, Relaxed);
}

/// Whether a command is being executed. Going idle keeps blue for [`BUSY_MIN_MS`].
pub fn set_busy(busy: bool) {
  let was = BUSY.swap(busy, Relaxed);
  if was && !busy {
    BUSY_HOLD_UNTIL_MS.store(now_ms().wrapping_add(BUSY_MIN_MS), Relaxed);
  }
}

/// A command timed out, was rejected, or was refused: red for [`ERROR_HOLD_MS`].
pub fn command_failed() {
  ERROR_UNTIL_MS.store(now_ms().wrapping_add(ERROR_HOLD_MS), Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Color {
  Red,
  Green,
  Blue,
  Purple,
}

impl Color {
  /// (red, green, blue): the byte order of this board's LED. Many WS2812s use green, red, blue.
  fn rgb(self) -> [u8; 3] {
    match self {
      Color::Red => [BRIGHTNESS, 0, 0],
      Color::Green => [0, BRIGHTNESS, 0],
      Color::Blue => [0, 0, BRIGHTNESS],
      Color::Purple => [BRIGHTNESS, 0, BRIGHTNESS],
    }
  }
}

/// The colour to show now, and why (for the log).
fn current(now: u32) -> (Color, &'static str) {
  if SETUP.load(Relaxed) {
    (Color::Purple, "setup mode")
  } else if !WIFI_OK.load(Relaxed) {
    (Color::Red, "Wi-Fi down")
  } else if !MQTT_OK.load(Relaxed) {
    (Color::Red, "MQTT disconnected")
  } else if let Some(err) = panel_error() {
    let why = match err {
      PanelError::NoStatus => "no controller status",
      PanelError::NoReplies => "no replies to our requests",
    };
    (Color::Red, why)
  } else if before(now, ERROR_UNTIL_MS.load(Relaxed)) {
    (Color::Red, "command failed")
  } else if BUSY.load(Relaxed)
    || UPDATING.load(Relaxed)
    || before(now, BUSY_HOLD_UNTIL_MS.load(Relaxed))
  {
    (Color::Blue, "executing command")
  } else {
    (Color::Green, "ok")
  }
}

/// WS2812 timing at 10 MHz (1 tick = 100 ns), from the datasheet.
const RESOLUTION: Hertz = Hertz(10_000_000);

struct Ws2812 {
  channel: TxChannelDriver<'static>,
  encoder: CopyEncoder,
  zero: Symbol,
  one: Symbol,
}

impl Ws2812 {
  fn new(pin: impl OutputPin + 'static) -> Result<Self, EspError> {
    let channel =
      TxChannelDriver::new(pin, &TxChannelConfig { resolution: RESOLUTION, ..Default::default() })?;
    let ns = Duration::from_nanos;
    Ok(Ws2812 {
      channel,
      encoder: CopyEncoder::new()?,
      zero: Symbol::new_with(RESOLUTION, PinState::High, ns(350), PinState::Low, ns(800))?,
      one: Symbol::new_with(RESOLUTION, PinState::High, ns(700), PinState::Low, ns(600))?,
    })
  }

  fn show(&mut self, color: Color) -> Result<(), EspError> {
    let mut symbols = [self.zero; 24];
    for (i, byte) in color.rgb().into_iter().enumerate() {
      for bit in 0..8 {
        if byte & (0x80 >> bit) != 0 {
          symbols[i * 8 + bit] = self.one;
        }
      }
    }
    // The line idles low afterwards, which is the WS2812 latch/reset.
    self.channel.send_and_wait(&mut self.encoder, &symbols, &TransmitConfig::default())
  }
}

/// Starts the LED thread. Call early: the LED is red until Wi-Fi, MQTT and the bus are up.
pub fn spawn(pin: impl OutputPin + Send + 'static) {
  // The RMT driver is created on the LED thread: its encoder handle isn't `Send`.
  let spawned =
    std::thread::Builder::new().name("status-led".into()).stack_size(4096).spawn(move || run(pin));
  if let Err(err) = spawned {
    error!("Failed to spawn the status LED thread: {:?}", err);
  }
}

fn run(pin: impl OutputPin + 'static) {
  let mut led = match Ws2812::new(pin) {
    Ok(led) => led,
    Err(err) => {
      error!("Status LED unavailable: {:?}", err);
      return;
    }
  };
  let mut shown: Option<Color> = None;
  let mut last_paint = 0u32;
  loop {
    let now = now_ms();
    let (color, why) = current(now);
    if shown != Some(color) || elapsed(now, last_paint) >= REFRESH_MS {
      if shown != Some(color) {
        info!("Status LED: {:?} ({})", color, why);
      }
      match led.show(color) {
        Ok(()) => {
          shown = Some(color);
          last_paint = now;
        }
        Err(err) => warn!("Status LED write failed: {:?}", err),
      }
    }
    std::thread::sleep(Duration::from_millis(100));
  }
}

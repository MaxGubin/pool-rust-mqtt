//! Holding the board's BOOT button (GPIO9) for [`HOLD`] while the controller runs restarts it
//! into setup mode (setup_portal.rs). The saved settings are kept.

use std::time::{Duration, Instant};

use esp_idf_svc::hal::{
  gpio::{InputPin, PinDriver, Pull},
  reset,
};
use log::*;

use crate::{settings::SettingsStore, status_led};

const HOLD: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

/// Starts the thread that watches the button.
pub fn spawn(pin: impl InputPin + Send + 'static, store: SettingsStore) {
  let spawned = std::thread::Builder::new()
    .name("setup-button".into())
    .stack_size(4096)
    .spawn(move || run(pin, store));
  if let Err(err) = spawned {
    error!("Failed to spawn the setup button thread: {:?}", err);
  }
}

fn run(pin: impl InputPin + 'static, store: SettingsStore) {
  let button = match PinDriver::input(pin, Pull::Up) {
    Ok(button) => button,
    Err(err) => {
      error!("Setup button unavailable: {:?}", err);
      return;
    }
  };
  let mut pressed_at: Option<Instant> = None;
  loop {
    std::thread::sleep(POLL);
    if button.is_high() {
      pressed_at = None;
      continue;
    }
    if pressed_at.get_or_insert_with(Instant::now).elapsed() < HOLD {
      continue;
    }
    if let Err(err) = store.request_setup() {
      error!("Can't request setup mode: {:?}", err);
      pressed_at = None;
      continue;
    }
    info!("BOOT held: entering setup mode when it is released");
    status_led::set_setup();
    // GPIO9 low during a reset can select the ROM's USB download mode, so wait for the release.
    while button.is_low() {
      std::thread::sleep(POLL);
    }
    std::thread::sleep(POLL);
    reset::restart();
  }
}

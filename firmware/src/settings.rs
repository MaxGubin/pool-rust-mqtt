//! Wi-Fi, MQTT and time zone settings, stored in flash (the `nvs` partition).
//!
//! They survive OTA updates and normal USB flashing; `scripts/run.sh --erase` clears them. They
//! are entered on the setup page (setup_portal.rs).
//!
//! A build can also carry initial settings, from the environment variables `WIFI_SSID`, `WIFI_PW`,
//! `MQTT_URL`, `MQTT_USER`, `MQTT_PW` and `POOL_TZ` (`--with-config` in `run.sh` and `ota.sh`).
//! They are copied to flash only if nothing is saved there, and never replace saved settings.
//!
//! NVS is not encrypted: someone with the board in hand can read the passwords.

use esp_idf_svc::{
  nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault},
  sys::EspError,
  wifi::AuthMethod,
};
use log::*;
use provisioning::{DEFAULT_TIME_ZONE, Settings};

const NAMESPACE: &str = "pool";
const KEY_SETTINGS: &str = "settings";
/// Set to run the setup page on the next boot.
const KEY_SETUP: &str = "setup";

pub struct SettingsStore(EspNvs<NvsDefault>);

impl SettingsStore {
  pub fn open(nvs: EspDefaultNvsPartition) -> Result<Self, EspError> {
    Ok(SettingsStore(EspNvs::new(nvs, NAMESPACE, true)?))
  }

  /// The saved settings, or else the ones in the build, which are then saved.
  pub fn load(&self) -> Option<Settings> {
    match self.read() {
      Ok(Some(settings)) => return Some(settings),
      Ok(None) => info!("No saved settings"),
      Err(err) => error!("Can't read the saved settings: {:?}", err),
    }
    let settings = built_in()?;
    info!("Using the settings in this build");
    if let Err(err) = self.save(&settings) {
      error!("Can't save the settings: {:?}", err);
    }
    Some(settings)
  }

  fn read(&self) -> Result<Option<Settings>, EspError> {
    let Some(len) = self.0.str_len(KEY_SETTINGS)? else { return Ok(None) };
    let mut buf = vec![0; len];
    let stored = self.0.get_str(KEY_SETTINGS, &mut buf)?;
    let settings = stored.and_then(Settings::from_stored);
    if settings.is_none() {
      error!("The saved settings are damaged; ignoring them");
    }
    Ok(settings)
  }

  pub fn save(&self, settings: &Settings) -> Result<(), EspError> {
    self.0.set_str(KEY_SETTINGS, &settings.to_stored())
  }

  /// Makes the next boot run the setup page.
  pub fn request_setup(&self) -> Result<(), EspError> {
    self.0.set_u8(KEY_SETUP, 1)
  }

  /// Whether the setup page was requested. Clears the request, so any later restart (e.g. a power
  /// cut) goes back to normal operation.
  pub fn take_setup_request(&self) -> bool {
    match self.0.remove(KEY_SETUP) {
      Ok(requested) => requested,
      Err(err) => {
        // Not treated as a request: if it can't be cleared, it would come back on every boot.
        error!("Can't clear the setup request: {:?}", err);
        false
      }
    }
  }
}

/// Settings compiled into this build, if any.
fn built_in() -> Option<Settings> {
  let settings = Settings {
    wifi_ssid: option_env!("WIFI_SSID")?.into(),
    wifi_password: option_env!("WIFI_PW").unwrap_or_default().into(),
    mqtt_url: option_env!("MQTT_URL")?.into(),
    mqtt_user: option_env!("MQTT_USER").unwrap_or_default().into(),
    mqtt_password: option_env!("MQTT_PW").unwrap_or_default().into(),
    time_zone: option_env!("POOL_TZ").unwrap_or(DEFAULT_TIME_ZONE).into(),
  };
  match settings.validate() {
    Ok(()) => Some(settings),
    Err(why) => {
      error!("Ignoring the settings in this build: {}", why);
      None
    }
  }
}

/// The weakest security to accept for a network with this password.
pub fn wifi_auth(password: &str) -> AuthMethod {
  if password.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal }
}

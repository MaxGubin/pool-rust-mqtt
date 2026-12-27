//! Over-the-air firmware updates.
//!
//! Flow:
//! 1. `scripts/ota.sh` builds the image, copies it to a LAN web server and publishes a retained
//!    [`TOPIC_AVAILABLE`] message: `{"version":"…","url":"http://…/x.bin","sha256":"<64 hex>"}`.
//! 2. The controller remembers it and reports it in [`TOPIC_STATE`]. Home Assistant's `update`
//!    entity then shows "update available".
//! 3. Pressing *Install* in Home Assistant (or `scripts/ota.sh --install`) publishes `install`
//!    to [`TOPIC_INSTALL`]. A worker thread downloads the image into the inactive app slot,
//!    checks its length and SHA-256, makes it the boot slot and restarts.
//! 4. The new firmware boots in "pending verify" state (rollback is enabled in
//!    `sdkconfig.defaults`). Once MQTT has been connected and it has run for
//!    [`HEALTHY_AFTER`], [`tick`] marks it valid. If it crashes or resets before that, or isn't
//!    healthy within [`ROLLBACK_AFTER`], the bootloader goes back to the previous image.
//!
//! Wi-Fi is not checked separately: MQTT can't connect without it, and MQTT is what a later
//! update needs. A broken bus link doesn't roll back, since another update can fix it.
//!
//! Settings live in NVS, which an update doesn't touch. An image built with `--with-config` also
//! contains the Wi-Fi and MQTT passwords (settings.rs), so images are served on the LAN only.

use std::{
  sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
  },
  time::Duration,
};

use esp_idf_svc::{
  http::{
    Method,
    client::{Configuration, EspHttpConnection},
  },
  ota::EspOta,
  sys,
};
use log::*;
use pentair::Clock;
use sha2::{Digest, Sha256};

use crate::{bus::EspClock, status_led};

/// This build's version, from `build.rs`: `<package version>+<git commit>[.dirty]`.
pub const FIRMWARE_VERSION: &str = env!("FIRMWARE_VERSION");

/// Retained release offer from `scripts/ota.sh`.
pub const TOPIC_AVAILABLE: &str = "pool/ota/available";
/// Command topic of the Home Assistant `update` entity: payload `install`.
pub const TOPIC_INSTALL: &str = "pool/ota/install";
/// Retained state for the `update` entity (installed / latest version, progress).
pub const TOPIC_STATE: &str = "pool/ota/state";
/// Payload on [`TOPIC_INSTALL`] that starts an update.
pub const PAYLOAD_INSTALL: &str = "install";

/// A new image is marked valid after MQTT has connected and it has run this long, so a crash
/// soon after boot still rolls back.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// A new image that isn't healthy by then is rolled back.
const ROLLBACK_AFTER: Duration = Duration::from_secs(300);
/// HTTP read and flash write chunk.
const CHUNK: usize = 4096;
/// Stack for the download thread (HTTP client, possibly TLS).
const WORKER_STACK: usize = 16 * 1024;

/// A release offered on [`TOPIC_AVAILABLE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
  pub version: String,
  pub url: String,
  pub sha256: [u8; 32],
}

/// What the `update` entity shows.
#[derive(Default)]
struct State {
  available: Option<Release>,
  /// Some while an update runs: percent done.
  progress: Option<u8>,
  /// Result of the last attempt, shown as the release summary.
  note: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State { available: None, progress: None, note: None });
/// Set when [`TOPIC_STATE`] needs republishing; the publisher loop calls [`take_state_json`].
static STATE_DIRTY: AtomicBool = AtomicBool::new(true);
/// The running image was booted for the first time after an update and isn't confirmed yet.
static PENDING_VERIFY: AtomicBool = AtomicBool::new(false);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
  let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
  let r = f(&mut s);
  STATE_DIRTY.store(true, Relaxed);
  r
}

/// Asks the publisher loop to republish [`TOPIC_STATE`] (e.g. after an MQTT reconnect).
pub fn mark_state_dirty() {
  STATE_DIRTY.store(true, Relaxed);
}

/// The [`TOPIC_STATE`] payload if it changed since the last call.
pub fn take_state_json() -> Option<String> {
  if !STATE_DIRTY.swap(false, Relaxed) {
    return None;
  }
  let s = STATE.lock().unwrap_or_else(|e| e.into_inner());
  Some(state_json(FIRMWARE_VERSION, &s))
}

fn state_json(installed: &str, s: &State) -> String {
  let latest = s.available.as_ref().map_or(installed, |r| r.version.as_str());
  let percent = s.progress.map_or("null".to_string(), |p| p.to_string());
  let summary = s.note.as_deref().unwrap_or("").replace(['"', '\\'], "'");
  format!(
    r#"{{"installed_version":"{}","latest_version":"{}","title":"Pool controller firmware","in_progress":{},"update_percentage":{},"release_summary":"{}"}}"#,
    json_safe(installed),
    json_safe(latest),
    s.progress.is_some(),
    percent,
    summary
  )
}

fn json_safe(s: &str) -> String {
  s.chars().filter(|c| *c != '"' && *c != '\\' && !c.is_control()).collect()
}

/// Handles a message on [`TOPIC_AVAILABLE`]. An empty payload withdraws the offer.
pub fn on_available(payload: &[u8]) {
  if payload.is_empty() {
    info!("OTA: release offer withdrawn");
    with_state(|s| s.available = None);
    return;
  }
  match parse_release(payload) {
    Some(r) => {
      info!("OTA: release {} offered at {}", r.version, r.url);
      with_state(|s| s.available = Some(r));
    }
    None => warn!("OTA: ignoring invalid release offer: {:?}", String::from_utf8_lossy(payload)),
  }
}

/// Handles a message on [`TOPIC_INSTALL`]: starts the download thread.
pub fn on_install(payload: &[u8]) {
  if payload != PAYLOAD_INSTALL.as_bytes() {
    warn!("OTA: ignoring {:?} on {}", String::from_utf8_lossy(payload), TOPIC_INSTALL);
    return;
  }
  let release = with_state(|s| {
    if s.progress.is_some() {
      return Err("an update is already running");
    }
    if PENDING_VERIFY.load(Relaxed) {
      return Err("the running image isn't confirmed yet; try again in a minute");
    }
    let r = s.available.clone().ok_or("no release offered on pool/ota/available")?;
    // Also stops a loop if someone publishes `install` retained.
    if r.version == FIRMWARE_VERSION {
      return Err("that version is already running");
    }
    s.progress = Some(0);
    s.note = None;
    Ok(r)
  });
  let release = match release {
    Ok(r) => r,
    Err(why) => {
      warn!("OTA: install refused: {why}");
      with_state(|s| {
        if s.progress.is_none() {
          s.note = Some(format!("Install refused: {why}"));
        }
      });
      return;
    }
  };
  let spawned = std::thread::Builder::new().stack_size(WORKER_STACK).spawn(move || {
    status_led::set_updating(true);
    let result = install(&release);
    status_led::set_updating(false);
    match result {
      Ok(()) => {
        info!("OTA: {} installed; restarting", release.version);
        with_state(|s| s.note = Some(format!("Installed {}, restarting", release.version)));
        // Let the publisher loop send the state before the restart.
        std::thread::sleep(Duration::from_secs(3));
        // SAFETY: plain FFI call; reboots the chip.
        unsafe { sys::esp_restart() };
      }
      Err(why) => {
        error!("OTA: update to {} failed: {why}", release.version);
        status_led::command_failed();
        with_state(|s| {
          s.progress = None;
          s.note = Some(format!("Update to {} failed: {why}", release.version));
        });
      }
    }
  });
  if let Err(err) = spawned {
    error!("OTA: can't start the download thread: {err}");
    with_state(|s| {
      s.progress = None;
      s.note = Some("Update failed: can't start the download thread".into());
    });
  }
}

/// Downloads `release` into the inactive slot and makes it the boot slot.
fn install(release: &Release) -> Result<(), String> {
  let https = release.url.starts_with("https://");
  let mut conn = EspHttpConnection::new(&Configuration {
    buffer_size: Some(CHUNK),
    timeout: Some(Duration::from_secs(30)),
    crt_bundle_attach: if https { Some(sys::esp_crt_bundle_attach) } else { None },
    ..Default::default()
  })
  .map_err(|e| format!("HTTP client: {e}"))?;
  conn.initiate_request(Method::Get, &release.url, &[]).map_err(|e| format!("request: {e}"))?;
  conn.initiate_response().map_err(|e| format!("response: {e}"))?;
  let status = conn.status();
  if status != 200 {
    return Err(format!("HTTP status {status}"));
  }
  let total: Option<usize> = conn.header("Content-Length").and_then(|v| v.parse().ok());
  info!("OTA: downloading {} ({:?} bytes)", release.url, total);

  let mut ota = EspOta::new().map_err(|e| format!("OTA: {e}"))?;
  // A known size erases only what's needed instead of the whole 1.9 MB slot.
  let mut update = match total {
    Some(n) => ota.initiate_update_with_known_size(n),
    None => ota.initiate_update(),
  }
  .map_err(|e| format!("starting the update: {e}"))?;

  let mut hasher = Sha256::new();
  let mut buf = vec![0u8; CHUNK];
  let mut done = 0usize;
  let mut last_percent = 0u8;
  loop {
    let n = conn.read(&mut buf).map_err(|e| format!("download: {e}"))?;
    if n == 0 {
      break;
    }
    hasher.update(&buf[..n]);
    update.write(&buf[..n]).map_err(|e| format!("flash write at {done}: {e}"))?;
    done += n;
    if let Some(t) = total.filter(|t| *t > 0) {
      let percent = (done * 100 / t).min(99) as u8;
      if percent >= last_percent + 5 {
        last_percent = percent;
        with_state(|s| s.progress = Some(percent));
      }
    }
  }
  if let Some(t) = total
    && t != done
  {
    return Err(format!("got {done} of {t} bytes"));
  }
  let digest: [u8; 32] = hasher.finalize().into();
  if digest != release.sha256 {
    return Err("SHA-256 mismatch".into());
  }
  // Also verifies the image's own checksum before switching the boot slot. Dropping `update`
  // on any error above aborts the update and leaves the boot slot unchanged.
  update.complete().map_err(|e| format!("image check: {e}"))?;
  with_state(|s| s.progress = Some(100));
  Ok(())
}

/// Call once at boot. If this image runs for the first time after an update, arms the rollback
/// timer: unless [`tick`] confirms it within [`ROLLBACK_AFTER`], the previous image comes back.
pub fn check_boot() {
  info!("Firmware {}", FIRMWARE_VERSION);
  // SAFETY: plain FFI calls with valid pointers.
  let pending = unsafe {
    let running = sys::esp_ota_get_running_partition();
    let mut state: sys::esp_ota_img_states_t = 0;
    sys::esp_ota_get_state_partition(running, &mut state) == sys::ESP_OK
      && state == sys::esp_ota_img_states_t_ESP_OTA_IMG_PENDING_VERIFY
  };
  // SAFETY: plain FFI call.
  if !unsafe { sys::esp_ota_get_last_invalid_partition() }.is_null() {
    warn!("OTA: a previous update was rolled back");
  }
  if !pending {
    return;
  }
  warn!(
    "OTA: new image, not confirmed yet; rollback in {}s unless healthy",
    ROLLBACK_AFTER.as_secs()
  );
  PENDING_VERIFY.store(true, Relaxed);
  with_state(|s| s.note = Some("New firmware, waiting to confirm it works".into()));
  // Separate thread: main may block (e.g. waiting for Wi-Fi) and never reach `tick`.
  let _ = std::thread::Builder::new().stack_size(4096).spawn(|| {
    std::thread::sleep(ROLLBACK_AFTER);
    if PENDING_VERIFY.load(Relaxed) {
      error!("OTA: new image not healthy in time; rolling back");
      // SAFETY: plain FFI call; reboots into the previous slot if there is one.
      let err = unsafe { sys::esp_ota_mark_app_invalid_rollback_and_reboot() };
      error!("OTA: rollback failed ({err}); keeping this image");
    }
  });
}

/// Call regularly from the main loop. Confirms a new image once it is healthy.
pub fn tick(mqtt_connected: bool) {
  if !PENDING_VERIFY.load(Relaxed) || !mqtt_connected {
    return;
  }
  if EspClock.now_ms() < HEALTHY_AFTER.as_millis() as u64 {
    return;
  }
  // SAFETY: plain FFI call.
  let err = unsafe { sys::esp_ota_mark_app_valid_cancel_rollback() };
  if err == sys::ESP_OK {
    info!("OTA: firmware {} confirmed", FIRMWARE_VERSION);
    PENDING_VERIFY.store(false, Relaxed);
    with_state(|s| s.note = Some(format!("Running {}", FIRMWARE_VERSION)));
  } else {
    error!("OTA: can't confirm the running image ({err})");
  }
}

/// Parses `{"version":"…","url":"…","sha256":"…"}`. Only the three string fields are read.
pub fn parse_release(payload: &[u8]) -> Option<Release> {
  let s = core::str::from_utf8(payload).ok()?;
  let version = json_string(s, "version")?;
  let url = json_string(s, "url")?;
  if version.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
    return None;
  }
  let hex = json_string(s, "sha256")?;
  let mut sha256 = [0u8; 32];
  if hex.len() != 64 {
    return None;
  }
  for (i, byte) in sha256.iter_mut().enumerate() {
    *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
  }
  Some(Release { version: version.to_string(), url: url.to_string(), sha256 })
}

/// The value of `"key": "value"` in a flat JSON object. Escapes are not supported (rejected).
fn json_string<'a>(s: &'a str, key: &str) -> Option<&'a str> {
  let quoted = format!("\"{key}\"");
  let rest = &s[s.find(&quoted)? + quoted.len()..];
  let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
  let value = &rest[..rest.find('"')?];
  (!value.contains('\\')).then_some(value)
}

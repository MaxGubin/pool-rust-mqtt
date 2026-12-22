//! Keeps the Pentair panel's clock right, using network time (SNTP).
//!
//! The panel runs its schedules from its own clock, which drifts, and it may not follow DST or a
//! power outage. The bus thread reads the panel's date and time ([`GetDateTime`]) after the first
//! controller status once SNTP has synced, and then every [`CHECK_EVERY_STATUSES`] statuses. If
//! it is more than [`MAX_DIFF_MINUTES`] off the local time, it sets it ([`SetDateTime`]).
//!
//! Local time uses [`TIME_ZONE`], a POSIX TZ string. Override it at build time with `POOL_TZ`,
//! e.g. `POOL_TZ="EST5EDT,M3.2.0,M11.1.0"`.

use esp_idf_svc::{sntp::EspSntp, sys};
use log::*;
use pentair::{
  AnyCommand, Clock, DateTime, Driver, GetDateTime, SetDateTime, Transport, TxId, TxOutcome,
};

/// Local time zone as a POSIX TZ string. Default: US Pacific, with DST.
pub const TIME_ZONE: &str = match option_env!("POOL_TZ") {
  Some(tz) => tz,
  None => "PST8PDT,M3.2.0,M11.1.0",
};
/// Statuses between checks. The controller sends one about every 2 s, so ~5.5 hours.
const CHECK_EVERY_STATUSES: u32 = 10_000;
/// Statuses before retrying a check that got no answer (~5 minutes).
const RETRY_AFTER_STATUSES: u32 = 150;
/// The panel reports whole minutes, so a correct panel is 0 or (at a minute boundary) 1 minute
/// off; anything more gets corrected.
const MAX_DIFF_MINUTES: u32 = 1;
/// System time before this year means SNTP hasn't synced yet.
const MIN_VALID_YEAR: u16 = 2025;

/// Sets the time zone and starts SNTP. Keep the returned handle alive for as long as network
/// time is needed (the whole program).
pub fn start_sntp() -> Result<EspSntp<'static>, sys::EspError> {
  // SAFETY: called once at startup, before other threads read the environment.
  unsafe {
    std::env::set_var("TZ", TIME_ZONE);
    sys::tzset();
  }
  info!("Starting SNTP; local time zone {}", TIME_ZONE);
  EspSntp::new_default()
}

/// The current local time, or `None` until SNTP has synced.
pub fn local_now() -> Option<DateTime> {
  // SAFETY: plain libc calls with valid pointers.
  let tm = unsafe {
    let now = sys::time(core::ptr::null_mut());
    let mut tm: sys::tm = core::mem::zeroed();
    if sys::localtime_r(&now, &mut tm).is_null() {
      return None;
    }
    tm
  };
  let year = u16::try_from(tm.tm_year + 1900).ok()?;
  if year < MIN_VALID_YEAR {
    return None;
  }
  // `auto_dst` is filled in from the panel's own setting before sending.
  DateTime::new(
    year,
    (tm.tm_mon + 1) as u8,
    tm.tm_mday as u8,
    tm.tm_hour as u8,
    tm.tm_min as u8,
    false,
  )
}

/// The current local time as `YYYY-MM-DDTHH:MM:SS`, or `None` until SNTP has synced.
pub fn local_iso() -> Option<String> {
  // SAFETY: plain libc calls with valid pointers.
  let tm = unsafe {
    let now = sys::time(core::ptr::null_mut());
    let mut tm: sys::tm = core::mem::zeroed();
    if sys::localtime_r(&now, &mut tm).is_null() {
      return None;
    }
    tm
  };
  (tm.tm_year + 1900 >= MIN_VALID_YEAR as i32).then(|| {
    format!(
      "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
      tm.tm_year + 1900,
      tm.tm_mon + 1,
      tm.tm_mday,
      tm.tm_hour,
      tm.tm_min,
      tm.tm_sec
    )
  })
}

fn fmt(t: &DateTime) -> String {
  format!("{:04}-{:02}-{:02} {:02}:{:02}", t.full_year(), t.month, t.day, t.hour, t.minute)
}

/// Clock check state machine, driven by the bus thread.
pub struct ClockSync {
  /// Statuses seen since the last check started.
  statuses: u32,
  /// Statuses to wait before the next check. 1 at boot: check after the first status.
  check_after: u32,
  /// `GetDateTime` in flight.
  reading: Option<TxId>,
  /// The panel's answer, to compare in [`ClockSync::poll`].
  received: Option<DateTime>,
  /// `SetDateTime` in flight, with the time sent.
  setting: Option<(TxId, DateTime)>,
  /// Logged once while waiting for SNTP.
  waiting_logged: bool,
}

impl ClockSync {
  pub fn new() -> Self {
    ClockSync {
      statuses: 0,
      check_after: 1,
      reading: None,
      received: None,
      setting: None,
      waiting_logged: false,
    }
  }

  /// Call for every controller status.
  pub fn on_status(&mut self) {
    self.statuses = self.statuses.saturating_add(1);
  }

  /// Call for every decoded message.
  pub fn on_message(&mut self, msg: &pentair::Message) {
    if let pentair::Message::DateTime(t) = msg
      && self.reading.is_some()
    {
      self.received = Some(*t);
    }
  }

  /// Call for every finished command. Returns true if it was one of ours.
  pub fn on_done(&mut self, id: TxId, outcome: TxOutcome) -> bool {
    if self.reading == Some(id) {
      self.reading = None;
      if !matches!(outcome, TxOutcome::Acked { .. }) && self.received.is_none() {
        warn!(
          "Clock sync: controller didn't answer the date/time request ({:?}); retrying in ~{} min",
          outcome,
          RETRY_AFTER_STATUSES * 2 / 60
        );
        self.schedule(RETRY_AFTER_STATUSES);
      }
      return true;
    }
    if let Some((set_id, t)) = self.setting
      && set_id == id
    {
      self.setting = None;
      match outcome {
        TxOutcome::Acked { .. } => info!("Clock sync: controller clock set to {}", fmt(&t)),
        other => {
          warn!("Clock sync: setting the controller clock failed ({:?})", other);
          self.schedule(RETRY_AFTER_STATUSES);
        }
      }
      return true;
    }
    false
  }

  fn schedule(&mut self, statuses: u32) {
    self.statuses = 0;
    self.check_after = statuses;
  }

  /// Starts a check when due, and acts on the panel's answer.
  pub fn poll<T: Transport, C: Clock>(&mut self, driver: &mut Driver<T, C>) {
    if let Some(panel) = self.received.take() {
      self.compare(driver, panel);
      return;
    }
    if self.reading.is_some() || self.setting.is_some() || self.statuses < self.check_after {
      return;
    }
    if local_now().is_none() {
      if !self.waiting_logged {
        self.waiting_logged = true;
        info!("Clock sync: waiting for network time");
      }
      return;
    }
    match driver.submit(AnyCommand::GetDateTime(GetDateTime)) {
      Ok(id) => {
        debug!("Clock sync: reading the controller clock (tx {})", id.0);
        self.reading = Some(id);
        self.schedule(CHECK_EVERY_STATUSES);
      }
      Err(err) => warn!("Clock sync: can't queue the date/time request: {}", err),
    }
  }

  fn compare<T: Transport, C: Clock>(&mut self, driver: &mut Driver<T, C>, panel: DateTime) {
    let Some(now) = local_now() else { return };
    let (Some(a), Some(b)) = (panel.minutes_since_2000(), now.minutes_since_2000()) else {
      warn!("Clock sync: controller reports an invalid date/time {:?}; setting it", panel);
      self.set(driver, now, panel.auto_dst);
      return;
    };
    let diff = a.abs_diff(b);
    if diff <= MAX_DIFF_MINUTES {
      info!("Clock sync: controller clock {} is correct (local {})", fmt(&panel), fmt(&now));
      return;
    }
    warn!(
      "Clock sync: controller clock {} is {} min off local {}; setting it",
      fmt(&panel),
      diff,
      fmt(&now)
    );
    self.set(driver, now, panel.auto_dst);
  }

  /// Keeps the panel's own "adjust for DST" setting.
  fn set<T: Transport, C: Clock>(
    &mut self,
    driver: &mut Driver<T, C>,
    now: DateTime,
    auto_dst: bool,
  ) {
    let time = DateTime { auto_dst, ..now };
    match driver.submit(AnyCommand::SetDateTime(SetDateTime { time })) {
      Ok(id) => self.setting = Some((id, time)),
      Err(err) => {
        warn!("Clock sync: can't queue the clock update: {}", err);
        self.schedule(RETRY_AFTER_STATUSES);
      }
    }
  }
}

impl Default for ClockSync {
  fn default() -> Self {
    Self::new()
  }
}

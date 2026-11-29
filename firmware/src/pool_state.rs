//! Last known pool state and when to publish it.

use std::time::{Duration, Instant};

use pentair::{CircuitId, ControllerStatus};

use crate::{circuits::Body, mqtt::PUBLISH_SPA_TEMP};

/// Republish interval when nothing changes (heartbeat).
const HEARTBEAT: Duration = Duration::from_secs(60);

/// Holds the last `ControllerStatus` and decides when to publish `pool/state`:
/// whenever the published values change, and every 60 s otherwise.
#[derive(Default)]
pub struct PoolState {
  last: Option<ControllerStatus>,
  last_payload: Option<String>,
  last_publish: Option<Instant>,
}

impl PoolState {
  /// Records a new status broadcast.
  pub fn update(&mut self, status: ControllerStatus) {
    self.last = Some(status);
  }

  /// Returns the `pool/state` payload if it should be published now.
  pub fn due(&mut self, now: Instant) -> Option<String> {
    let payload = state_json(self.last.as_ref()?);
    let changed = self.last_payload.as_deref() != Some(payload.as_str());
    let heartbeat = self.last_publish.is_none_or(|t| now.duration_since(t) >= HEARTBEAT);
    if !(changed || heartbeat) {
      return None;
    }
    self.last_publish = Some(now);
    self.last_payload = Some(payload.clone());
    Some(payload)
  }
}

/// `pool/state` JSON, as consumed by the Home Assistant discovery templates in `mqtt.rs`.
/// `circuits_on` lists the ids of circuits that are on, e.g. `[6,13]`; `body` is Pool, Spa or Off.
fn state_json(s: &ControllerStatus) -> String {
  let spa =
    if PUBLISH_SPA_TEMP { format!(r#","spa_temp":{}"#, s.spa_water.value) } else { String::new() };
  let on: Vec<String> = s.circuits.iter_on().map(|c| c.0.to_string()).collect();
  format!(
    r#"{{"pool_on":{},"spa_on":{},"body":"{}","circuits_on":[{}],"water_temp":{},"air_temp":{},"solar_temp":{}{}}}"#,
    s.circuits.is_on(CircuitId::POOL),
    s.circuits.is_on(CircuitId::SPA),
    Body::of(&s.circuits).label(),
    on.join(","),
    s.water.value,
    s.air.value,
    s.solar.value,
    spa,
  )
}

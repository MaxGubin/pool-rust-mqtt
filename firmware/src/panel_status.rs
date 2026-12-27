//! Tells Home Assistant whether the link to the Pentair panel works ([`TOPIC_PANEL`]).
//!
//! `pool/availability` only covers the controller's MQTT connection. If the RS-485 link fails, the
//! controller stays online and `pool/state` keeps its last values, so the link has its own status.
//! The errors are the ones that turn the status LED red; see [`status_led::panel_error`].

use std::time::{Duration, Instant};

use crate::status_led::{self, PanelError};

/// Retained JSON, e.g. `{"problem":true,"error":"no_status"}`.
pub const TOPIC_PANEL: &str = "pool/panel";

/// Time after startup for the first status to arrive before its absence is reported.
const STARTUP_GRACE: Duration = Duration::from_secs(15);
/// Republish interval when nothing changes, in case a message got lost.
const HEARTBEAT: Duration = Duration::from_secs(60);

pub struct PanelStatus {
  started: Instant,
  /// What was last published, and when. `None` after a disconnect.
  published: Option<(Option<PanelError>, Instant)>,
}

impl PanelStatus {
  /// Create when the bus thread starts.
  pub fn new(now: Instant) -> Self {
    PanelStatus { started: now, published: None }
  }

  /// The [`TOPIC_PANEL`] payload if it should be published now: on a change, after an MQTT
  /// reconnect, and every minute.
  pub fn due(&mut self, now: Instant, mqtt_connected: bool) -> Option<String> {
    if !mqtt_connected {
      self.published = None;
      return None;
    }
    let error = status_led::panel_error();
    if error == Some(PanelError::NoStatus) && now.duration_since(self.started) < STARTUP_GRACE {
      return None;
    }
    if self.published.is_some_and(|(e, at)| e == error && now.duration_since(at) < HEARTBEAT) {
      return None;
    }
    self.published = Some((error, now));
    let name = match error {
      None => "none",
      Some(PanelError::NoStatus) => "no_status",
      Some(PanelError::NoReplies) => "no_replies",
    };
    Some(format!(r#"{{"problem":{},"error":"{name}"}}"#, error.is_some()))
  }
}

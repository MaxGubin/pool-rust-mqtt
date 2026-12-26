//! The controller's settings, their validation, and their stored form.

use std::fmt;

use crate::form::{encode, field, parse_form};

/// US Pacific, with DST, as a POSIX TZ string.
pub const DEFAULT_TIME_ZONE: &str = "PST8PDT,M3.2.0,M11.1.0";

/// Everything that used to be compiled into the firmware.
#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
  pub wifi_ssid: String,
  /// Empty for an open network.
  pub wifi_password: String,
  /// `mqtt://host[:port]`, or `mqtts://` for TLS.
  pub mqtt_url: String,
  /// Empty if the broker needs no login.
  pub mqtt_user: String,
  pub mqtt_password: String,
  /// POSIX TZ string.
  pub time_zone: String,
}

/// Leaves the passwords out, so settings can be logged.
impl fmt::Debug for Settings {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Settings")
      .field("wifi_ssid", &self.wifi_ssid)
      .field("mqtt_url", &self.mqtt_url)
      .field("mqtt_user", &self.mqtt_user)
      .field("time_zone", &self.time_zone)
      .finish_non_exhaustive()
  }
}

impl Settings {
  /// Checks the values. The error is a sentence for the person filling in the form.
  pub fn validate(&self) -> Result<(), &'static str> {
    let all = [
      &self.wifi_ssid,
      &self.wifi_password,
      &self.mqtt_url,
      &self.mqtt_user,
      &self.mqtt_password,
      &self.time_zone,
    ];
    // Also keeps NUL out of the C strings these become.
    if all.iter().any(|s| s.chars().any(char::is_control)) {
      return Err("Values can't contain control characters.");
    }
    if self.wifi_ssid.is_empty() || self.wifi_ssid.len() > 32 {
      return Err("The Wi-Fi name must be 1 to 32 characters.");
    }
    let pw = &self.wifi_password;
    let hex_key = pw.len() == 64 && pw.bytes().all(|b| b.is_ascii_hexdigit());
    if !(pw.is_empty() || (8..=63).contains(&pw.len()) || hex_key) {
      return Err("The Wi-Fi password must be 8 to 63 characters.");
    }
    if !valid_broker_url(&self.mqtt_url) {
      return Err("The MQTT broker must look like mqtt://192.168.1.10:1883.");
    }
    if self.mqtt_user.len() > 64 || self.mqtt_password.len() > 128 {
      return Err("The MQTT user or password is too long.");
    }
    if self.time_zone.is_empty() || self.time_zone.len() > 64 || !self.time_zone.is_ascii() {
      return Err("The time zone must be a POSIX TZ string, such as PST8PDT,M3.2.0,M11.1.0.");
    }
    Ok(())
  }

  /// One string for flash. A single value, so a power cut can't leave half of the settings saved.
  pub fn to_stored(&self) -> String {
    [
      ("ssid", &self.wifi_ssid),
      ("wifi_pw", &self.wifi_password),
      ("mqtt_url", &self.mqtt_url),
      ("mqtt_user", &self.mqtt_user),
      ("mqtt_pw", &self.mqtt_password),
      ("tz", &self.time_zone),
    ]
    .map(|(name, value)| format!("{name}={}", encode(value)))
    .join("&")
  }

  /// Reads [`Self::to_stored`]. `None` if it is damaged or invalid.
  pub fn from_stored(stored: &str) -> Option<Self> {
    let fields = parse_form(stored).ok()?;
    let get = |name| field(&fields, name).map(str::to_string);
    let settings = Settings {
      wifi_ssid: get("ssid")?,
      wifi_password: get("wifi_pw")?,
      mqtt_url: get("mqtt_url")?,
      mqtt_user: get("mqtt_user")?,
      mqtt_password: get("mqtt_pw")?,
      time_zone: get("tz")?,
    };
    settings.validate().ok()?;
    Some(settings)
  }

  /// Settings from a posted setup form.
  ///
  /// The page never shows saved passwords, so a blank one means "keep it", but only while what it
  /// belongs to is unchanged. Otherwise pointing the broker URL at another machine would send that
  /// machine the saved password.
  pub fn from_form(body: &str, saved: Option<&Settings>) -> Result<Self, &'static str> {
    let fields = parse_form(body).map_err(|_| "The form could not be read. Please try again.")?;
    let get = |name| field(&fields, name).unwrap_or("");

    let wifi_ssid = get("ssid").to_string();
    let wifi_password = match get("wifi_pw") {
      _ if field(&fields, "wifi_open").is_some() => String::new(),
      "" => saved
        .filter(|s| s.wifi_ssid == wifi_ssid && !s.wifi_password.is_empty())
        .map(|s| s.wifi_password.clone())
        .ok_or("Enter the Wi-Fi password, or tick \"no password\" for an open network.")?,
      pw => pw.to_string(),
    };

    let mqtt_url = get("mqtt_url").trim().trim_end_matches('/').to_string();
    let mqtt_user = get("mqtt_user").trim().to_string();
    let mqtt_password = match get("mqtt_pw") {
      _ if mqtt_user.is_empty() => String::new(),
      "" => saved
        .filter(|s| s.mqtt_url == mqtt_url && s.mqtt_user == mqtt_user)
        .map(|s| s.mqtt_password.clone())
        .ok_or("Enter the MQTT password. It is needed again when the broker or user changes.")?,
      pw => pw.to_string(),
    };

    let time_zone = match get("tz").trim() {
      "" => DEFAULT_TIME_ZONE.to_string(),
      tz => tz.to_string(),
    };
    let settings =
      Settings { wifi_ssid, wifi_password, mqtt_url, mqtt_user, mqtt_password, time_zone };
    settings.validate()?;
    Ok(settings)
  }
}

/// What was posted, unchecked, to show the form again after an error. The passwords are not
/// echoed, so `wifi_password` only says whether the network was marked as open.
pub fn posted_values(body: &str) -> Option<Settings> {
  let fields = parse_form(body).ok()?;
  let get = |name| field(&fields, name).unwrap_or("").to_string();
  let open = field(&fields, "wifi_open").is_some();
  Some(Settings {
    wifi_ssid: get("ssid"),
    wifi_password: if open { String::new() } else { "-".into() },
    mqtt_url: get("mqtt_url"),
    mqtt_user: get("mqtt_user"),
    mqtt_password: String::new(),
    time_zone: get("tz"),
  })
}

fn valid_broker_url(url: &str) -> bool {
  let Some(rest) = url.strip_prefix("mqtt://").or_else(|| url.strip_prefix("mqtts://")) else {
    return false;
  };
  let (host, port) = rest.split_once(':').map_or((rest, None), |(h, p)| (h, Some(p)));
  url.len() <= 128
    && !host.is_empty()
    && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p != 0))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample() -> Settings {
    Settings {
      wifi_ssid: "Home & Pool".into(),
      wifi_password: "p%ss=w+rd&1".into(),
      mqtt_url: "mqtt://192.168.1.10:1883".into(),
      mqtt_user: "pool-controller".into(),
      mqtt_password: "s3cret".into(),
      time_zone: DEFAULT_TIME_ZONE.into(),
    }
  }

  fn form(ssid: &str, wifi_pw: &str, url: &str, user: &str, mqtt_pw: &str) -> String {
    [
      ("ssid", ssid),
      ("wifi_pw", wifi_pw),
      ("mqtt_url", url),
      ("mqtt_user", user),
      ("mqtt_pw", mqtt_pw),
    ]
    .map(|(n, v)| format!("{n}={}", encode(v)))
    .join("&")
  }

  #[test]
  fn stored_round_trip() {
    assert_eq!(Settings::from_stored(&sample().to_stored()), Some(sample()));
  }

  #[test]
  fn damaged_storage_is_rejected() {
    assert_eq!(Settings::from_stored(""), None);
    assert_eq!(Settings::from_stored("ssid=x&wifi_pw="), None);
  }

  #[test]
  fn worst_case_fits_an_nvs_string() {
    let s = Settings {
      wifi_ssid: "&".repeat(32),
      wifi_password: "&".repeat(63),
      mqtt_url: format!("mqtt://{}", "h".repeat(121)),
      mqtt_user: "&".repeat(64),
      mqtt_password: "&".repeat(128),
      time_zone: "&".repeat(64),
    };
    assert_eq!(s.validate(), Ok(()));
    assert!(s.to_stored().len() < 4000);
  }

  #[test]
  fn debug_hides_passwords() {
    let text = format!("{:?}", sample());
    assert!(!text.contains("s3cret") && !text.contains("p%ss"), "{text}");
  }

  #[test]
  fn blank_passwords_keep_the_saved_ones() {
    let s = sample();
    let body = form(&s.wifi_ssid, "", &s.mqtt_url, &s.mqtt_user, "");
    assert_eq!(Settings::from_form(&body, Some(&s)), Ok(s));
  }

  #[test]
  fn blank_passwords_are_not_reused_elsewhere() {
    let s = sample();
    let other_wifi = form("Other", "", &s.mqtt_url, &s.mqtt_user, "");
    assert!(Settings::from_form(&other_wifi, Some(&s)).is_err());
    let other_broker = form(&s.wifi_ssid, "", "mqtt://10.0.0.66", &s.mqtt_user, "");
    assert!(Settings::from_form(&other_broker, Some(&s)).is_err());
    let first_setup = form(&s.wifi_ssid, "", &s.mqtt_url, &s.mqtt_user, "x");
    assert!(Settings::from_form(&first_setup, None).is_err());
  }

  #[test]
  fn open_wifi_and_anonymous_broker() {
    let body = form("Cafe", "", "mqtt://broker.local/", "", "") + "&wifi_open=on";
    let s = Settings::from_form(&body, None).unwrap();
    assert_eq!((s.wifi_password.as_str(), s.mqtt_password.as_str()), ("", ""));
    assert_eq!(s.mqtt_url, "mqtt://broker.local");
    assert_eq!(s.time_zone, DEFAULT_TIME_ZONE);
  }

  #[test]
  fn validation() {
    let bad = |change: fn(&mut Settings)| {
      let mut s = sample();
      change(&mut s);
      assert!(s.validate().is_err(), "{s:?}");
    };
    bad(|s| s.wifi_ssid = String::new());
    bad(|s| s.wifi_ssid = "x".repeat(33));
    bad(|s| s.wifi_password = "short".into());
    bad(|s| s.wifi_password = "z".repeat(64));
    bad(|s| s.mqtt_password = "a\0b".into());
    bad(|s| s.time_zone = String::new());
    for url in
      ["", "192.168.1.10", "http://x", "mqtt://", "mqtt://h:0", "mqtt://h:99999", "mqtt://a b"]
    {
      assert!(!valid_broker_url(url), "{url}");
    }
    for url in ["mqtt://h", "mqtt://192.168.1.10:1883", "mqtts://a.example.com:8883"] {
      assert!(valid_broker_url(url), "{url}");
    }
  }
}

//! The setup page. Plain HTML with no external files: captive-portal browsers are limited, and there
//! is no internet on the setup network. The only script adds the Show buttons for the passwords; the
//! page works without it.

use crate::settings::{DEFAULT_TIME_ZONE, Settings};

const HEAD: &str = include_str!("page.html");

/// Suggestions for the time zone field: (POSIX TZ string, name).
const TIME_ZONES: [(&str, &str); 7] = [
  (DEFAULT_TIME_ZONE, "US Pacific"),
  ("MST7MDT,M3.2.0,M11.1.0", "US Mountain"),
  ("MST7", "Arizona"),
  ("CST6CDT,M3.2.0,M11.1.0", "US Central"),
  ("EST5EDT,M3.2.0,M11.1.0", "US Eastern"),
  ("AKST9AKDT,M3.2.0,M11.1.0", "Alaska"),
  ("HST10", "Hawaii"),
];

/// Makes the Show / Hide buttons work. They are hidden in the HTML, so without scripts there are no
/// dead buttons.
const SHOW_PASSWORDS: &str = r#"<script>
document.querySelectorAll('.pw').forEach(function (row) {
  var input = row.querySelector('input'), button = row.querySelector('button');
  button.hidden = false;
  button.onclick = function () {
    var show = input.type === 'password';
    input.type = show ? 'text' : 'password';
    button.textContent = show ? 'Hide' : 'Show';
  };
});
</script>"#;

fn escape(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  for c in s.chars() {
    match c {
      '&' => out.push_str("&amp;"),
      '<' => out.push_str("&lt;"),
      '>' => out.push_str("&gt;"),
      '"' => out.push_str("&quot;"),
      '\'' => out.push_str("&#39;"),
      c => out.push(c),
    }
  }
  out
}

/// The form, filled in from `values` except for the passwords: the saved settings, or what was
/// just posted if it had an `error`. `has_saved` tells whether a blank password can keep a saved
/// one. `networks` are the names found by the Wi-Fi scan.
pub fn render_form(
  values: Option<&Settings>,
  has_saved: bool,
  networks: &[String],
  error: Option<&str>,
) -> String {
  let value = |get: fn(&Settings) -> &str, default: &str| escape(values.map_or(default, get));
  let ssid = value(|s| &s.wifi_ssid, "");
  let url = value(|s| &s.mqtt_url, "mqtt://");
  let user = value(|s| &s.mqtt_user, "pool-controller");
  let tz = value(|s| &s.time_zone, DEFAULT_TIME_ZONE);
  let open = if values.is_some_and(|s| s.wifi_password.is_empty()) { " checked" } else { "" };
  let error =
    error.map_or(String::new(), |e| format!("<p class=\"error\" role=\"alert\">{}</p>", escape(e)));
  let (wifi_hint, mqtt_hint) = if has_saved {
    (
      "<small>Leave blank to keep the saved password.</small>",
      "<small>Leave blank to keep the saved password, unless the broker or user changes.</small>",
    )
  } else {
    ("", "")
  };
  let networks: String =
    networks.iter().map(|n| format!("<option value=\"{}\">", escape(n))).collect();
  let zones: String = TIME_ZONES
    .iter()
    .map(|(tz, name)| format!("<option value=\"{}\">{name}</option>", escape(tz)))
    .collect();

  format!(
    r#"{HEAD}<h1>Pool controller setup</h1>
{error}<form method="post" action="/save" autocomplete="off">
<h2>Wi-Fi</h2>
<label>Network name <input name="ssid" list="networks" value="{ssid}" maxlength="32" autocapitalize="none" autocorrect="off" spellcheck="false" required></label>
<datalist id="networks">{networks}</datalist>
<small>2.4 GHz networks only.</small>
<label for="wifi_pw">Password</label>
<div class="pw"><input id="wifi_pw" name="wifi_pw" type="password" maxlength="64" autocomplete="new-password" autocapitalize="none" autocorrect="off" spellcheck="false"><button type="button" aria-controls="wifi_pw" hidden>Show</button></div>
{wifi_hint}
<label><input name="wifi_open" type="checkbox"{open}> This network has no password</label>
<h2>MQTT broker</h2>
<label>Address <input name="mqtt_url" value="{url}" maxlength="128" inputmode="url" autocapitalize="none" autocorrect="off" spellcheck="false" required></label>
<small>For example mqtt://192.168.1.10:1883, or mqtts:// for TLS.</small>
<label>User <input name="mqtt_user" value="{user}" maxlength="64" autocapitalize="none" autocorrect="off" spellcheck="false"></label>
<label for="mqtt_pw">Password</label>
<div class="pw"><input id="mqtt_pw" name="mqtt_pw" type="password" maxlength="128" autocomplete="new-password" autocapitalize="none" autocorrect="off" spellcheck="false"><button type="button" aria-controls="mqtt_pw" hidden>Show</button></div>
{mqtt_hint}
<h2>Clock</h2>
<label>Time zone <input name="tz" list="zones" value="{tz}" maxlength="64" autocapitalize="none" autocorrect="off" spellcheck="false"></label>
<datalist id="zones">{zones}</datalist>
<small>A POSIX time zone string. The default is US Pacific.</small>
<button>Save and restart</button>
</form>
{SHOW_PASSWORDS}
</body>
</html>
"#
  )
}

/// Shown after saving, just before the controller restarts.
pub fn render_saved(settings: &Settings) -> String {
  format!(
    r#"{HEAD}<h1>Saved</h1>
<p>The controller is restarting and will join <strong>{}</strong>. This setup network now disappears.</p>
<p>The status LED turns green once Wi-Fi, MQTT and the pool panel are all connected. If it stays red, hold the BOOT button for 5 seconds, until the LED turns purple, then let go to return to this page.</p>
</body>
</html>
"#,
    escape(&settings.wifi_ssid)
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn saved() -> Settings {
    Settings {
      wifi_ssid: "\"><script>".into(),
      wifi_password: "wifi-secret".into(),
      mqtt_url: "mqtt://10.0.0.2".into(),
      mqtt_user: "me".into(),
      mqtt_password: "mqtt-secret".into(),
      time_zone: "MST7".into(),
    }
  }

  #[test]
  fn never_contains_passwords() {
    let page = render_form(Some(&saved()), true, &[], None) + &render_saved(&saved());
    assert!(!page.contains("wifi-secret") && !page.contains("mqtt-secret"));
  }

  #[test]
  fn escapes_values_and_scanned_names() {
    let page = render_form(Some(&saved()), true, &["<img src=x>".into()], Some("a<b"));
    assert!(!page.contains("\"><script>") && !page.contains("<img") && !page.contains("a<b"));
    assert!(page.contains("value=\"mqtt://10.0.0.2\""));
  }
}

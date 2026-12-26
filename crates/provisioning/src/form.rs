//! `application/x-www-form-urlencoded`: what the setup page posts, and how settings are stored.

/// The body isn't valid URL-encoded UTF-8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormError;

/// Decodes a form body into (name, value) pairs.
pub fn parse_form(body: &str) -> Result<Vec<(String, String)>, FormError> {
  body
    .split('&')
    .filter(|pair| !pair.is_empty())
    .map(|pair| {
      let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
      Ok((decode(name)?, decode(value)?))
    })
    .collect()
}

/// The value of the first field called `name`.
pub(crate) fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
  fields.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn decode(s: &str) -> Result<String, FormError> {
  let mut out = Vec::with_capacity(s.len());
  let mut bytes = s.bytes();
  while let Some(b) = bytes.next() {
    out.push(match b {
      b'+' => b' ',
      b'%' => {
        let mut digit =
          || bytes.next().and_then(|b| (b as char).to_digit(16)).map(|d| d as u8).ok_or(FormError);
        (digit()? << 4) | digit()?
      }
      b => b,
    });
  }
  String::from_utf8(out).map_err(|_| FormError)
}

pub(crate) fn encode(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  for b in s.bytes() {
    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
      out.push(b as char);
    } else {
      out.push_str(&format!("%{b:02X}"));
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn round_trips_awkward_values() {
    for s in ["", "a b", "p&ss=w%rd+", "Café ☕", "\"'<>"] {
      assert_eq!(decode(&encode(s)).as_deref(), Ok(s));
    }
  }

  #[test]
  fn parses_browser_encoding() {
    let fields = parse_form("ssid=My+Net%21&open=on&empty=&bare").unwrap();
    assert_eq!(field(&fields, "ssid"), Some("My Net!"));
    assert_eq!(field(&fields, "open"), Some("on"));
    assert_eq!(field(&fields, "empty"), Some(""));
    assert_eq!(field(&fields, "bare"), Some(""));
    assert_eq!(field(&fields, "missing"), None);
  }

  #[test]
  fn rejects_bad_encoding() {
    for body in ["a=%", "a=%4", "a=%zz", "a=%ff"] {
      assert_eq!(parse_form(body), Err(FormError), "{body}");
    }
  }
}

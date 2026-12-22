//! The panel's date and time (IntelliTouch / EasyTouch).
//!
//! | Message | Action | Payload |
//! |---|---|---|
//! | [`GetDateTime`] → controller | 197 | `[0]` |
//! | [`DateTime`] ← controller | 5 | `[hour, minute, day of week, day, month, year, 0, auto DST]` |
//! | [`SetDateTime`] → controller | 133 | same 8 bytes as action 5; ACKed with action 1 `[133]` |
//!
//! The day of week is a bitmask: Sunday = `0x01`, Monday = `0x02`, … Saturday = `0x40`. The year
//! is years since 2000. Byte 6 is always 0.
//!
//! The controller status broadcast ([`crate::ControllerStatus`]) also carries hour and minute
//! every ~2 s; use [`GetDateTime`] when the date is needed too.
//!
//! Layouts come from nodejs-poolController (`EasyTouchBoard.ts` `setDateTimeAsync`,
//! `EquipmentStateMessage.ts` action 5). They are not verified against our panel yet.

use crate::{
  address::{Address, Device},
  command::Command,
  config::REQUEST_OFFSET,
  error::DecodeError,
  frame::{Frame, FrameKind, Header, Payload},
  message::{Decode, Message},
};

/// Payload length of actions 5 and 133.
pub const DATE_TIME_LEN: usize = 8;

/// The panel's date and time: action 5 from the controller, and the body of [`SetDateTime`].
///
/// Fields are the raw wire values. [`DateTime::new`] builds a validated value with the day of
/// week computed from the date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
  /// Hour, 0..=23.
  pub hour: u8,
  /// Minute, 0..=59.
  pub minute: u8,
  /// Day-of-week bitmask: Sunday = `0x01` … Saturday = `0x40`. See [`DateTime::weekday`].
  pub day_of_week: u8,
  /// Day of month, 1..=31.
  pub day: u8,
  /// Month, 1..=12.
  pub month: u8,
  /// Years since 2000.
  pub year: u8,
  /// Byte 7: the panel adjusts for daylight saving time by itself.
  pub auto_dst: bool,
}

impl DateTime {
  /// Response action (and request action − 192).
  pub const ACTION: u8 = 5;

  /// A validated date and time with the day of week filled in. `year` is the full year
  /// (2000..=2255). Returns `None` for an impossible date or time.
  pub fn new(year: u16, month: u8, day: u8, hour: u8, minute: u8, auto_dst: bool) -> Option<Self> {
    if !(2000..=2255).contains(&year)
      || !(1..=12).contains(&month)
      || day == 0
      || day > days_in_month(year, month)
      || hour > 23
      || minute > 59
    {
      return None;
    }
    Some(DateTime {
      hour,
      minute,
      day_of_week: 1 << weekday_of(year, month, day),
      day,
      month,
      year: (year - 2000) as u8,
      auto_dst,
    })
  }

  /// Day of week, 0 = Sunday … 6 = Saturday. `None` unless exactly one bit of
  /// [`DateTime::day_of_week`] (0x01..=0x40) is set.
  pub fn weekday(&self) -> Option<u8> {
    let d = self.day_of_week;
    (d.count_ones() == 1 && d < 0x80).then(|| d.trailing_zeros() as u8)
  }

  /// The full year (2000 + [`DateTime::year`]).
  pub fn full_year(&self) -> u16 {
    2000 + self.year as u16
  }

  /// Minutes since 2000-01-01 00:00, for comparing two times (e.g. the panel's with a network
  /// clock). `None` if the date or time fields are out of range. Ignores the day of week.
  pub fn minutes_since_2000(&self) -> Option<u32> {
    let year = self.full_year();
    if !(1..=12).contains(&self.month)
      || self.day == 0
      || self.day > days_in_month(year, self.month)
      || self.hour > 23
      || self.minute > 59
    {
      return None;
    }
    let mut days: u32 = (2000..year).map(|y| if is_leap(y) { 366 } else { 365 }).sum();
    days += (1..self.month).map(|m| days_in_month(year, m) as u32).sum::<u32>();
    days += self.day as u32 - 1;
    Some((days * 24 + self.hour as u32) * 60 + self.minute as u32)
  }

  /// Encodes the 8-byte payload used by actions 5 and 133.
  pub fn payload(&self) -> [u8; DATE_TIME_LEN] {
    [
      self.hour,
      self.minute,
      self.day_of_week,
      self.day,
      self.month,
      self.year,
      0,
      self.auto_dst as u8,
    ]
  }

  fn from_payload(p: &[u8]) -> Result<Self, DecodeError> {
    if p.len() < DATE_TIME_LEN {
      return Err(DecodeError::TooShort { need: DATE_TIME_LEN, got: p.len() });
    }
    Ok(DateTime {
      hour: p[0],
      minute: p[1],
      day_of_week: p[2],
      day: p[3],
      month: p[4],
      year: p[5],
      auto_dst: p[7] == 1,
    })
  }
}

impl Decode for DateTime {
  fn matches(header: &Header) -> bool {
    // The controller also sends action 5 to pumps (a pump command), so exclude those.
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.src == Address::CONTROLLER
      && !matches!(header.dst.device(), Device::Pump(_))
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    DateTime::from_payload(&frame.payload)
  }
}

/// Asks the controller for its date and time (action 197, payload `[0]`).
/// Completes when a [`DateTime`] arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GetDateTime;

impl Command for GetDateTime {
  const ACTION: u8 = REQUEST_OFFSET + DateTime::ACTION;

  fn payload(&self) -> Payload {
    Payload::from_slice(&[0]).unwrap_or_default()
  }

  fn is_response(&self, msg: &Message, _our_addr: Address) -> bool {
    matches!(msg, Message::DateTime(_))
  }
}

impl Decode for GetDateTime {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.dst == Address::CONTROLLER
  }

  fn decode(_frame: &Frame) -> Result<Self, DecodeError> {
    Ok(GetDateTime)
  }
}

/// Sets the panel's clock and calendar (action 133). Completes on the controller's ACK.
///
/// Build the value with [`DateTime::new`] so the day of week matches the date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetDateTime {
  /// The new date and time.
  pub time: DateTime,
}

impl Command for SetDateTime {
  const ACTION: u8 = 133;

  fn payload(&self) -> Payload {
    // Cannot fail: 8 bytes fit in the payload capacity.
    Payload::from_slice(&self.time.payload()).unwrap_or_default()
  }
}

impl Decode for SetDateTime {
  fn matches(header: &Header) -> bool {
    header.kind == FrameKind::A5
      && header.action == Self::ACTION
      && header.dst == Address::CONTROLLER
  }

  fn decode(frame: &Frame) -> Result<Self, DecodeError> {
    Ok(SetDateTime { time: DateTime::from_payload(&frame.payload)? })
  }
}

fn is_leap(year: u16) -> bool {
  year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_in_month(year: u16, month: u8) -> u8 {
  match month {
    2 if is_leap(year) => 29,
    2 => 28,
    4 | 6 | 9 | 11 => 30,
    _ => 31,
  }
}

/// Day of week, 0 = Sunday (Sakamoto's method). Valid for the Gregorian calendar.
fn weekday_of(year: u16, month: u8, day: u8) -> u8 {
  const T: [u16; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
  let y = if month < 3 { year - 1 } else { year };
  ((y + y / 4 - y / 100 + y / 400 + T[month as usize - 1] + day as u16) % 7) as u8
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::message::decode;

  #[test]
  fn njspc_capture_decodes() {
    // From njsPC: [165,1,15,16,5,8][15,10,8,1,8,18,0,1] = 15:10, Wednesday 1 Aug 2018, auto DST.
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 5, &[15, 10, 8, 1, 8, 18, 0, 1])
      .unwrap();
    let Message::DateTime(t) = decode(f) else { panic!() };
    assert_eq!(t, DateTime::new(2018, 8, 1, 15, 10, true).unwrap());
    assert_eq!(t.weekday(), Some(3));
    assert_eq!(t.full_year(), 2018);
  }

  #[test]
  fn set_matches_njspc_capture() {
    // From njsPC: [165,33,16,34,133,8],[13,10,16,29,8,19,0,0] = 13:10, Thursday 29 Aug 2019.
    let set = SetDateTime { time: DateTime::new(2019, 8, 29, 13, 10, false).unwrap() };
    assert_eq!(SetDateTime::ACTION, 133);
    assert_eq!(&set.payload()[..], &[13, 10, 16, 29, 8, 19, 0, 0]);
    let ack = Message::Ack(crate::Ack {
      from: Address::CONTROLLER,
      to: Address::DEFAULT_BRIDGE,
      acked_action: 133,
    });
    assert!(set.is_response(&ack, Address::DEFAULT_BRIDGE));
  }

  #[test]
  fn requests_decode_when_sent_to_the_controller() {
    let f =
      Frame::a5(1, Address::CONTROLLER, Address(34), 133, &[13, 10, 16, 29, 8, 19, 0, 0]).unwrap();
    let want = SetDateTime { time: DateTime::new(2019, 8, 29, 13, 10, false).unwrap() };
    assert_eq!(decode(f), Message::SetDateTime { from: Address(34), cmd: want });

    let f = Frame::a5(1, Address::CONTROLLER, Address(32), 197, &[0]).unwrap();
    assert_eq!(decode(f), Message::GetDateTime { from: Address(32) });
  }

  #[test]
  fn get_date_time() {
    assert_eq!(GetDateTime::ACTION, 197);
    assert_eq!(&GetDateTime.payload()[..], &[0]);
    let t = DateTime::new(2026, 12, 21, 9, 5, true).unwrap();
    let reply =
      Frame::a5(1, Address::DEFAULT_BRIDGE, Address::CONTROLLER, 5, &t.payload()).unwrap();
    assert!(GetDateTime.is_response(&decode(reply), Address::DEFAULT_BRIDGE));
  }

  #[test]
  fn pump_command_is_not_a_date() {
    let f = Frame::a5(0, Address(96), Address::CONTROLLER, 5, &[1]).unwrap();
    assert!(!matches!(decode(f), Message::DateTime(_)));
  }

  #[test]
  fn too_short() {
    let f = Frame::a5(1, Address::BROADCAST, Address::CONTROLLER, 5, &[15, 10, 8]).unwrap();
    assert!(decode(f).is_malformed());
  }

  #[test]
  fn minutes_since_2000() {
    let m = |y, mo, d, h, mi| DateTime::new(y, mo, d, h, mi, false).unwrap().minutes_since_2000();
    assert_eq!(m(2000, 1, 1, 0, 0), Some(0));
    assert_eq!(m(2000, 1, 1, 1, 2), Some(62));
    assert_eq!(m(2000, 3, 1, 0, 0), Some((31 + 29) * 1440));
    assert_eq!(m(2001, 1, 1, 0, 0), Some(366 * 1440));
    // Across midnight and a year end: one minute apart.
    assert_eq!(m(2026, 12, 31, 23, 59).unwrap() + 1, m(2027, 1, 1, 0, 0).unwrap());
    assert_eq!(m(2024, 2, 29, 0, 0).unwrap() + 1440, m(2024, 3, 1, 0, 0).unwrap());
    // Raw values from the wire are checked.
    let mut t = DateTime::new(2026, 1, 1, 0, 0, false).unwrap();
    t.month = 13;
    assert_eq!(t.minutes_since_2000(), None);
    t.month = 2;
    t.day = 30;
    assert_eq!(t.minutes_since_2000(), None);
  }

  #[test]
  fn validation_and_weekdays() {
    assert_eq!(DateTime::new(2026, 12, 21, 0, 0, false).unwrap().weekday(), Some(1)); // Monday
    assert_eq!(DateTime::new(2000, 1, 1, 0, 0, false).unwrap().weekday(), Some(6)); // Saturday
    assert_eq!(DateTime::new(2024, 2, 29, 23, 59, false).unwrap().day_of_week, 0x10); // Thursday
    assert!(DateTime::new(2023, 2, 29, 0, 0, false).is_none());
    assert!(DateTime::new(2100, 2, 29, 0, 0, false).is_none());
    assert!(DateTime::new(2026, 4, 31, 0, 0, false).is_none());
    assert!(DateTime::new(2026, 13, 1, 0, 0, false).is_none());
    assert!(DateTime::new(2026, 1, 1, 24, 0, false).is_none());
    assert!(DateTime::new(2026, 1, 1, 0, 60, false).is_none());
    assert!(DateTime::new(1999, 1, 1, 0, 0, false).is_none());
    let mut t = DateTime::new(2026, 1, 1, 0, 0, false).unwrap();
    t.day_of_week = 0x03;
    assert_eq!(t.weekday(), None);
  }
}

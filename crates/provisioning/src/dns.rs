//! Captive-portal DNS: every name resolves to the controller, so a phone that joins the setup
//! network finds the setup page and offers to open it.

use std::net::Ipv4Addr;

const HEADER: usize = 12;
const TYPE_A: [u8; 2] = [0, 1];
const CLASS_IN: [u8; 2] = [0, 1];

/// The reply to a DNS `query`, or `None` if it isn't a plain one-question query. Address (A)
/// questions get `ip`; others (e.g. AAAA) get an empty answer, so clients fall back to IPv4.
pub fn dns_reply(query: &[u8], ip: Ipv4Addr) -> Option<Vec<u8>> {
  let header = query.get(..HEADER)?;
  let is_response = header[2] & 0x80 != 0;
  let opcode = header[2] & 0x78;
  if is_response || opcode != 0 || header[4..6] != [0, 1] {
    return None;
  }
  // The question: length-prefixed labels up to an empty one, then type and class.
  let mut end = HEADER;
  loop {
    match *query.get(end)? {
      0 => break,
      len if len < 64 => end += 1 + usize::from(len),
      _ => return None,
    }
  }
  let question = query.get(HEADER..end + 5)?;
  let type_and_class = &question[question.len() - 4..];
  let answer = type_and_class[..2] == TYPE_A && type_and_class[2..] == CLASS_IN;

  let mut reply = Vec::with_capacity(HEADER + question.len() + 16);
  reply.extend_from_slice(&header[..2]);
  // Response, authoritative; "recursion desired" is copied from the query. No error.
  reply.extend_from_slice(&[0x84 | (header[2] & 1), 0]);
  reply.extend_from_slice(&[0, 1, 0, u8::from(answer), 0, 0, 0, 0]);
  reply.extend_from_slice(question);
  if answer {
    reply.extend_from_slice(&[0xC0, HEADER as u8]); // the name in the question
    reply.extend_from_slice(&TYPE_A);
    reply.extend_from_slice(&CLASS_IN);
    // TTL 0: the phone must not remember this address once it's back on a normal network.
    reply.extend_from_slice(&[0, 0, 0, 0, 0, 4]);
    reply.extend_from_slice(&ip.octets());
  }
  Some(reply)
}

#[cfg(test)]
mod tests {
  use super::*;

  const IP: Ipv4Addr = Ipv4Addr::new(192, 168, 4, 1);

  fn query(qtype: u8) -> Vec<u8> {
    let mut q = vec![0xAB, 0xCD, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    q.extend_from_slice(b"\x05apple\x03com\x00");
    q.extend_from_slice(&[0, qtype, 0, 1]);
    q
  }

  #[test]
  fn answers_a_queries() {
    let r = dns_reply(&query(1), IP).unwrap();
    assert_eq!(r[..8], [0xAB, 0xCD, 0x85, 0, 0, 1, 0, 1]);
    assert_eq!(r[r.len() - 6..], [0, 4, 192, 168, 4, 1]);
  }

  #[test]
  fn other_types_get_no_answer() {
    let q = query(28);
    let r = dns_reply(&q, IP).unwrap();
    assert_eq!(r[6..8], [0, 0]);
    assert_eq!(r.len(), q.len());
  }

  #[test]
  fn trailing_records_are_dropped() {
    // Many clients append an EDNS record.
    let mut q = query(1);
    q[11] = 1;
    q.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
    let r = dns_reply(&q, IP).unwrap();
    assert_eq!(r[8..12], [0, 0, 0, 0]);
  }

  #[test]
  fn malformed_input_never_panics() {
    let q = query(1);
    for len in 0..q.len() {
      assert_eq!(dns_reply(&q[..len], IP), None);
    }
    let mut response = q.clone();
    response[2] |= 0x80;
    assert_eq!(dns_reply(&response, IP), None);
    let mut pointer = q;
    pointer[12] = 0xC0;
    assert_eq!(dns_reply(&pointer, IP), None);
  }
}

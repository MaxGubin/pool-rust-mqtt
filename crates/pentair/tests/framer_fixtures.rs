//! Framer tests against the `pool.log` capture and corruption cases (design doc §3.3).

mod common;

use common::{STREAM, fixture_frames, run, wire};
use pentair::{Address, Frame, FrameError, Framer};
use proptest::prelude::*;

/// Expected output: every fixture frame, in order, as wire bytes.
fn expected() -> Vec<Vec<u8>> {
  fixture_frames()
}

fn as_wire(results: &[Result<Frame, FrameError>]) -> Vec<Vec<u8>> {
  results.iter().map(|r| wire(r.as_ref().expect("no framing errors"))).collect()
}

#[test]
fn fixture_whole() {
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, STREAM.chunks(64));
  assert_eq!(as_wire(&out), expected());
  assert_eq!(fr.stats().frames_ok as usize, expected().len());
  assert_eq!(fr.stats().bad_checksum, 0);
  assert_eq!(fr.stats().bytes_skipped, 0);
}

#[test]
fn byte_at_a_time() {
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, STREAM.chunks(1));
  assert_eq!(as_wire(&out), expected());
}

proptest! {
  #[test]
  fn fixture_chunked(sizes in proptest::collection::vec(1usize..=64, 1..64)) {
    // Split the stream using the random sizes, cycling through them.
    let mut chunks = Vec::new();
    let mut pos = 0;
    let mut i = 0;
    while pos < STREAM.len() {
      let n = sizes[i % sizes.len()].min(STREAM.len() - pos);
      chunks.push(&STREAM[pos..pos + n]);
      pos += n;
      i += 1;
    }
    let mut fr: Framer = Framer::new();
    let out = run(&mut fr, chunks);
    prop_assert_eq!(as_wire(&out), expected());
  }
}

#[test]
fn partial_feed() {
  // Three 39-byte status frames back to back; Framer<150> can't take 200 bytes at once.
  let frames = fixture_frames();
  let status: Vec<u8> = frames.iter().find(|f| f.len() > 30).unwrap().clone();
  let mut data = Vec::new();
  while data.len() < 200 {
    data.extend_from_slice(&status);
  }
  let total_frames = data.len() / status.len();
  let mut fr: Framer<150> = Framer::new();
  let accepted = fr.feed(&data);
  assert!(accepted < data.len(), "accepted {accepted}");
  let mut got = 0;
  let mut rest = &data[accepted..];
  loop {
    while let Some(r) = fr.next_frame() {
      assert_eq!(wire(&r.unwrap()), status);
      got += 1;
    }
    if rest.is_empty() {
      break;
    }
    let used = fr.feed(rest);
    assert!(used > 0, "after draining there must be room");
    rest = &rest[used..];
  }
  assert_eq!(got, total_frames, "no bytes lost");
}

#[test]
fn need_more() {
  let frame = &fixture_frames()[0];
  let mut fr: Framer = Framer::new();
  let half = frame.len() / 2;
  fr.feed(&frame[..half]);
  assert_eq!(fr.next_frame(), None);
  fr.feed(&frame[half..]);
  assert_eq!(wire(&fr.next_frame().unwrap().unwrap()), *frame);
  assert_eq!(fr.next_frame(), None);
}

#[test]
fn bad_checksum_recovers() {
  let frames = fixture_frames();
  let mut corrupted = frames[0].clone();
  let last = corrupted.len() - 1;
  corrupted[last] ^= 0x01;
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, [corrupted.as_slice(), frames[1].as_slice()]);
  assert_eq!(out.len(), 2);
  assert!(matches!(out[0], Err(FrameError::BadChecksum { .. })));
  assert_eq!(wire(out[1].as_ref().unwrap()), frames[1]);
  assert_eq!(fr.stats().bad_checksum, 1);
}

#[test]
fn overlength_recovers() {
  let valid = &fixture_frames()[0];
  let mut data = vec![0xFF, 0x00, 0xFF, 0xA5, 0x01, 0x0F, 0x10, 0x02, 0xC8, 0x11, 0x22, 0x33];
  data.extend_from_slice(valid);
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, [data.as_slice()]);
  assert_eq!(out[0], Err(FrameError::Overlength { len: 0xC8 }));
  assert_eq!(wire(out.last().unwrap().as_ref().unwrap()), *valid);
  assert_eq!(fr.stats().overlength, 1);
}

#[test]
fn embedded_frame_njspc_example() {
  // nodejs-poolController (Messages.ts, RKS 06-06-20): an IntelliValve A5 frame interrupting a
  // chlorinator exchange: [16, 2, 240][255, 0, 255, 165, 1, 16, 12, 82, 8, ...][16, 2, 80, 17, 0][115, 16, 3]
  let data: Vec<u8> = vec![
    16, 2, 240, 255, 0, 255, 165, 1, 16, 12, 82, 8, 0, 128, 216, 128, 57, 64, 25, 166, 4, 44, 16,
    2, 80, 17, 0, 115, 16, 3,
  ];
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, [data.as_slice()]);
  let frames: Vec<Frame> = out.into_iter().map(|r| r.unwrap()).collect();
  assert_eq!(frames.len(), 2);
  assert_eq!(frames[0].header.src, Address(12));
  assert_eq!(frames[0].header.action, 82);
  assert_eq!(frames[1].header.kind, pentair::FrameKind::Chlorinator);
  assert_eq!(frames[1].header.action, 17);
}

#[test]
fn embedded_frame_in_runaway_chlorinator() {
  // A valid chlorinator start whose frame is cut off by an A5 frame: no `10 03` within 25
  // bytes → runaway; the rewind must still find the A5 frame and the one after it.
  // The runaway is only detected once more than 25 bytes follow the chlorinator header; until
  // then the Framer keeps waiting (two short pump frames are 24 bytes), so a status frame follows.
  let frames = fixture_frames();
  let status = frames.iter().find(|f| f.len() > 30).unwrap().clone();
  let expected = vec![frames[0].clone(), frames[1].clone(), status.clone()];
  let mut data = vec![0x10, 0x02, 0x50, 0x11];
  for f in &expected {
    data.extend_from_slice(f);
  }
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, [data.as_slice()]);
  assert!(out.contains(&Err(FrameError::Runaway)));
  let ok: Vec<Vec<u8>> = out.iter().filter_map(|r| r.as_ref().ok()).map(wire).collect();
  assert_eq!(ok, expected);
}

#[test]
fn noise_only() {
  // Deterministic pseudo-random noise (xorshift).
  let mut x: u32 = 0x1234_5678;
  let noise: Vec<u8> = (0..1024)
    .map(|_| {
      x ^= x << 13;
      x ^= x >> 17;
      x ^= x << 5;
      x as u8
    })
    .collect();
  let mut fr: Framer = Framer::new();
  let out = run(&mut fr, noise.chunks(64));
  let frames = out.iter().filter(|r| r.is_ok()).count();
  assert_eq!(frames, 0);
  let skipped = fr.stats().bytes_skipped;
  assert!((1000..=1024).contains(&skipped), "skipped {skipped}");
}

proptest! {
  #[test]
  fn encode_roundtrip(
    sub in any::<u8>(), dst in any::<u8>(), src in any::<u8>(), action in any::<u8>(),
    payload in proptest::collection::vec(any::<u8>(), 0..=75),
  ) {
    let f = Frame::a5(sub, Address(dst), Address(src), action, &payload).unwrap();
    let bytes = wire(&f);
    let mut fr: Framer = Framer::new();
    let out = run(&mut fr, [bytes.as_slice()]);
    prop_assert_eq!(out, vec![Ok(f)]);
  }
}

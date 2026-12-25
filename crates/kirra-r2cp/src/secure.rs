//! The authenticated session — the host half of `session.hpp` and of
//! `encode_authenticated`/`decode_authenticated` in `wire.cpp`.
//!
//! Pure: bytes in, bytes out, time as a parameter. `PROTOCOL.md` §Session is the
//! specification and the firmware is normative.
//!
//! The device key proves the board's identity once per session; every later
//! frame uses keys derived for that session, so a recording from another session
//! is refused. The board names the image it runs, and an image other than the
//! expected one is refused before anything is commanded.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::{
    body, parse, seal, DecodeError, Frame, MessageType, FLAG_AUTH_TAG, FLAG_RESPONSE,
    KNOWN_FLAG_MASK, MAX_PAYLOAD,
};

pub type Key = [u8; 32];
pub const TAG_SIZE: usize = 16;

/// `"SNPR"`, the big-endian implementation id of a Snapper board.
pub const SNAPPER_ID: u32 = u32::from_be_bytes(*b"SNPR");
const HOST_ID: u32 = u32::from_be_bytes(*b"KRB1");
/// Sequence numbers each direction has used once a session is ready.
pub const HANDSHAKE_SEQUENCES: u32 = 2;

fn mac(key: &[u8], parts: &[&[u8]]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac
}

fn mac_bytes(key: &[u8], parts: &[&[u8]]) -> Key {
    mac(key, parts).finalize().into_bytes().into()
}

/// Encode a tagged frame, trailing delimiter included.
///
/// # Errors
/// An over-long payload or an undefined flag, as `wire.cpp` refuses them.
pub fn encode_authenticated(frame: &Frame, key: &Key) -> Result<Vec<u8>, DecodeError> {
    if frame.payload.len() > MAX_PAYLOAD - TAG_SIZE {
        return Err(DecodeError::InvalidLength);
    }
    if frame.flags & !KNOWN_FLAG_MASK != 0 {
        return Err(DecodeError::InvalidFlags);
    }
    let mut bytes = body(frame, frame.flags | FLAG_AUTH_TAG, TAG_SIZE);
    let tag = mac_bytes(key, &[&bytes]);
    bytes.extend_from_slice(&tag[..TAG_SIZE]);
    Ok(seal(bytes))
}

/// Decode a tagged frame (without its delimiter). The payload is released only
/// after the tag verifies, in constant time.
///
/// # Errors
/// [`DecodeError::AuthFailed`] for a missing or wrong tag; otherwise as
/// [`crate::decode`].
pub fn decode_authenticated(encoded: &[u8], key: &Key) -> Result<Frame, DecodeError> {
    let (bytes, mut frame) = parse(encoded)?;
    if frame.flags & FLAG_AUTH_TAG == 0 || frame.payload.len() < TAG_SIZE {
        return Err(DecodeError::AuthFailed);
    }
    let (signed, tag) = bytes.split_at(bytes.len() - TAG_SIZE);
    mac(key, &[signed])
        .verify_truncated_left(tag)
        .map_err(|_| DecodeError::AuthFailed)?;
    frame.payload.truncate(frame.payload.len() - TAG_SIZE);
    frame.flags &= !FLAG_AUTH_TAG;
    Ok(frame)
}

/// Read the device key from a board's 72-byte provision record.
#[must_use]
pub fn device_key(record: &[u8]) -> Option<Key> {
    if record.len() != 72
        || &record[..8] != b"KR2KEY01"
        || Sha256::digest(&record[..40])[..] != record[40..]
    {
        return None;
    }
    record[8..40].try_into().ok()
}

/// What a board says about itself, under its device key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Board {
    /// `major << 16 | minor << 8 | patch`.
    pub version: u32,
    pub boot: u32,
    pub attempt: u32,
}

/// Why an authentic board was refused. Silence is not one of these: a board with
/// another key does not answer at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureError {
    /// It proved the key but is not a Snapper board, or its proof is malformed.
    NotSnapper,
    /// It runs an image other than the expected one.
    WrongImage { reported: Key },
    /// It answered, then never confirmed the session.
    NotConfirmed,
    /// The session opened but no ROBOT_STATE followed, so its clock is unknown.
    NoReports,
}

/// A HELLO that is waiting for its answer.
#[derive(Debug)]
pub struct Probe {
    nonce: [u8; 16],
    wire: Vec<u8>,
}

/// An identified board that still has to confirm the session keys.
#[derive(Debug)]
pub struct Pending {
    pub board: Board,
    session: Session,
    transcript: Key,
}

impl Probe {
    /// `nonce` must be unpredictable; it makes the board's answer fresh.
    #[must_use]
    pub fn new(device_key: &Key, nonce: [u8; 16]) -> Self {
        let mut payload = nonce.to_vec();
        payload.extend_from_slice(&HOST_ID.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&[1, 1]);
        payload.extend_from_slice(&(MAX_PAYLOAD as u16).to_le_bytes());
        let frame = Frame::new(MessageType::Hello, 1, 0).with_payload(&payload);
        let wire = encode_authenticated(&frame, device_key).expect("a fixed-size HELLO fits");
        Self { nonce, wire }
    }

    #[must_use]
    pub fn wire(&self) -> &[u8] {
        &self.wire
    }

    /// Offer one received frame (without its delimiter). `None` means it is not
    /// an answer to this probe.
    ///
    /// # Errors
    /// [`SecureError`] when the authentic answer is unacceptable.
    pub fn answer(
        &self,
        device_key: &Key,
        image: &Key,
        encoded: &[u8],
    ) -> Option<Result<Pending, SecureError>> {
        let frame = decode_authenticated(encoded, device_key).ok()?;
        let p = &frame.payload;
        if frame.message_type != MessageType::Capabilities
            || frame.flags != FLAG_RESPONSE
            || p.len() < 20
            || p[4..20] != self.nonce
        {
            return None;
        }
        if p.len() != 84 || p[..4] != SNAPPER_ID.to_be_bytes() {
            return Some(Err(SecureError::NotSnapper));
        }
        let proof = mac_bytes(
            device_key,
            &[b"R2CP-SNPR-MCU-NONCE", &p[36..44], &self.nonce],
        );
        if p[20..36] != proof[..16] {
            return Some(Err(SecureError::NotSnapper));
        }
        let mut reported = [0u8; 32];
        reported.copy_from_slice(&p[52..84]);
        if reported != *image {
            return Some(Err(SecureError::WrongImage { reported }));
        }
        let u32_at = |i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
        // HKDF-SHA256 (RFC 5869), one block for each direction.
        let prk = mac_bytes(&p[4..36], &[device_key]);
        let transcript = Sha256::new()
            .chain_update(&self.wire)
            .chain_update(encoded)
            .chain_update([0u8])
            .finalize()
            .into();
        Some(Ok(Pending {
            board: Board {
                version: u32_at(48),
                boot: u32_at(36),
                attempt: u32_at(40),
            },
            session: Session {
                up: mac_bytes(&prk, &[b"R2CP-SBC-TO-MCU-V1\x01"]),
                down: mac_bytes(&prk, &[b"R2CP-MCU-TO-SBC-V1\x01"]),
                last_received: HANDSHAKE_SEQUENCES - 1,
                offset_us: None,
            },
            transcript,
        }))
    }
}

impl Pending {
    /// The frame that proves this end holds the session keys.
    #[must_use]
    pub fn confirmation(&self) -> Vec<u8> {
        let mut payload = b"HFIN".to_vec();
        payload.extend_from_slice(&self.transcript);
        let frame = Frame::new(MessageType::Hello, HANDSHAKE_SEQUENCES, 0).with_payload(&payload);
        encode_authenticated(&frame, &self.session.up).expect("a fixed-size HELLO fits")
    }

    /// Whether `encoded` is the board's own confirmation.
    pub fn confirmed_by(&mut self, encoded: &[u8]) -> bool {
        self.session.open(encoded, 0).is_some_and(|f| {
            f.message_type == MessageType::Capabilities
                && f.payload.len() == 36
                && f.payload[..4] == *b"MFIN"
                && f.payload[4..] == self.transcript
        })
    }

    #[must_use]
    pub fn into_session(self) -> Session {
        self.session
    }
}

/// How fast the estimate of board time falls behind between reports, in parts of
/// the elapsed time. The board runs on an internal oscillator that is off by up
/// to 1%, so losing 2% keeps the estimate from ever running ahead of it.
const CLOCK_MARGIN: i64 = 50;

/// Keys and replay state of one confirmed session.
#[derive(Debug)]
pub struct Session {
    up: Key,
    down: Key,
    last_received: u32,
    /// (board time minus local time, local time it was learned).
    offset_us: Option<(i64, u64)>,
}

impl Session {
    /// Decode one frame received at `now_us`. Frames that are not authentic or
    /// not newer than the last one give `None`.
    pub fn open(&mut self, encoded: &[u8], now_us: u64) -> Option<Frame> {
        let frame = decode_authenticated(encoded, &self.down).ok()?;
        if frame.sequence <= self.last_received {
            return None;
        }
        self.last_received = frame.sequence;
        if frame.source_time_us != 0 {
            // A frame can only arrive late, so the largest offset is the best.
            let seen = signed(frame.source_time_us) - signed(now_us);
            let offset = self.offset_at(now_us).map_or(seen, |old| old.max(seen));
            self.offset_us = Some((offset, now_us));
        }
        Some(frame)
    }

    /// Encode a command and stamp it with the board time at which it was made.
    ///
    /// `frame.source_time_us` says when that was, on the clock of `now_us`. Zero, or
    /// a time still to come, means now. Sending a command again with its first time
    /// therefore does not make it any younger.
    ///
    /// The board refuses a command from its future or too far in its past, so a
    /// command that a buffer held back is refused instead of obeyed late.
    ///
    /// # Errors
    /// As [`encode_authenticated`].
    pub fn seal(&self, mut frame: Frame, now_us: u64) -> Result<Vec<u8>, DecodeError> {
        let made_us = match frame.source_time_us {
            0 => now_us,
            made => made.min(now_us),
        };
        frame.source_time_us = self
            .offset_at(now_us)
            .and_then(|offset| u64::try_from(signed(made_us) + offset).ok())
            .unwrap_or(0);
        encode_authenticated(&frame, &self.up)
    }

    /// Whether a board report has set the clock.
    #[must_use]
    pub fn synchronized(&self) -> bool {
        self.offset_us.is_some()
    }

    fn offset_at(&self, now_us: u64) -> Option<i64> {
        let (offset, learned) = self.offset_us?;
        Some(offset - signed(now_us.saturating_sub(learned)) / CLOCK_MARGIN)
    }
}

fn signed(us: u64) -> i64 {
    i64::try_from(us).unwrap_or(i64::MAX / 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            up: [1; 32],
            down: [2; 32],
            last_received: 2,
            offset_us: None,
        }
    }

    fn report(sequence: u32, at: u64) -> Vec<u8> {
        let frame = Frame::new(MessageType::RobotState, sequence, at);
        let mut wire = encode_authenticated(&frame, &[2; 32]).unwrap();
        wire.pop();
        wire
    }

    fn stamp(session: &Session, now: u64) -> u64 {
        stamp_made(session, 0, now)
    }

    fn stamp_made(session: &Session, made: u64, now: u64) -> u64 {
        let mut wire = session
            .seal(Frame::new(MessageType::Arm, 3, made), now)
            .unwrap();
        wire.pop();
        decode_authenticated(&wire, &[1; 32])
            .unwrap()
            .source_time_us
    }

    #[test]
    fn a_replayed_or_altered_report_is_refused() {
        let mut s = session();
        assert!(s.open(&report(5, 10), 0).is_some());
        assert!(s.open(&report(5, 10), 0).is_none());
        assert!(s.open(&report(4, 10), 0).is_none());
        let plain = crate::encode(&Frame::new(MessageType::RobotState, 9, 10)).unwrap();
        assert!(s.open(&plain[..plain.len() - 1], 0).is_none());
        let mut bent = report(9, 10);
        *bent.last_mut().unwrap() ^= 1;
        assert!(s.open(&bent, 0).is_none());
        assert!(s.open(&report(9, 10), 0).is_some());
    }

    #[test]
    fn a_command_is_stamped_with_board_time_and_never_in_its_future() {
        let mut s = session();
        assert_eq!(stamp(&s, 500), 0, "no clock yet: the board refuses it");
        s.open(&report(3, 1_000_000), 5_000_000).unwrap();
        assert_eq!(stamp(&s, 5_000_000), 1_000_000);
        // 100 ms later: 100 ms on, less the 2% margin.
        assert_eq!(stamp(&s, 5_100_000), 1_098_000);
        // A report that waited 3 s in a buffer does not pull the clock back.
        s.open(&report(4, 1_100_000), 8_100_000).unwrap();
        assert_eq!(stamp(&s, 8_100_000), 4_038_000);
        // A slow board (1%) is still never overtaken.
        let mut slow = session();
        for i in 0..200u64 {
            let now = i * 1_000_000;
            slow.open(&report(3 + i as u32, 1 + now / 100 * 99), now);
            assert!(stamp(&slow, now + 900_000) <= 1 + (now + 900_000) / 100 * 99);
        }
    }

    #[test]
    fn a_command_sent_again_keeps_its_age() {
        let mut s = session();
        s.open(&report(3, 1_000_000), 5_000_000).unwrap();
        assert_eq!(stamp_made(&s, 5_000_000, 5_000_000), 1_000_000);
        // 100 ms later the same command is still from then, less the 2% margin.
        assert_eq!(stamp_made(&s, 5_000_000, 5_100_000), 998_000);
        // A time still to come counts as now; one before the board's start is refused.
        assert_eq!(stamp_made(&s, 9_000_000, 5_000_000), 1_000_000);
        assert_eq!(stamp_made(&s, 1, 5_000_000), 0);
    }

    #[test]
    fn a_damaged_provision_record_is_refused() {
        let mut record = b"KR2KEY01".to_vec();
        record.extend_from_slice(&[7; 32]);
        let digest = Sha256::digest(&record);
        record.extend_from_slice(&digest);
        assert_eq!(device_key(&record), Some([7; 32]));
        record[9] ^= 1;
        assert_eq!(device_key(&record), None);
        assert_eq!(device_key(&record[..71]), None);
    }
}

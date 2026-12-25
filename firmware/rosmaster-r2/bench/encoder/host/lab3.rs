// Included as link::lab3 only in the private copy built for this bench.
use super::{Peer, SerialLink};
use crate::{
    cobs_decode, cobs_encode, crc32c, FLAG_AUTH_TAG, FLAG_RESPONSE, HEADER_SIZE, MAGIC,
    MAX_ENCODED_FRAME,
};
use hmac::{Hmac, Mac};
use nix::poll::{poll, PollFd, PollFlags};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

type H = Hmac<Sha256>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn mac(key: &[u8], parts: &[&[u8]]) -> H {
    let mut h = H::new_from_slice(key).expect("HMAC accepts variable length keys");
    for part in parts {
        h.update(part);
    }
    h
}
fn tag(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    mac(key, parts).finalize().into_bytes().into()
}
fn header(kind: u8, flags: u8, payload: usize, seq: u32) -> Vec<u8> {
    let mut h = MAGIC.to_le_bytes().to_vec();
    h.extend([1, 0, kind, flags]);
    h.extend(((payload + 16) as u16).to_le_bytes());
    h.extend(seq.to_le_bytes());
    h.extend([0; 8]);
    h
}
fn request(seq: u32, payload: &[u8], key: &[u8]) -> Vec<u8> {
    let mut body = header(1, FLAG_AUTH_TAG, payload.len(), seq);
    body.extend(payload);
    let full = tag(key, &[&body]);
    body.extend(&full[..16]);
    body.extend(crc32c(&body).to_le_bytes());
    let mut wire = cobs_encode(&body);
    wire.push(0);
    wire
}
fn next_frame(file: &mut File, until: Instant) -> Result<Vec<u8>> {
    let mut wire = Vec::new();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err("UART frame deadline expired".into()); }
        let mut fds = [PollFd::new(file.as_fd(), PollFlags::POLLIN)];
        if poll(&mut fds, left.as_millis().clamp(1, 35000) as u16)? == 0 { continue; }
        let mut byte = [0];
        file.read_exact(&mut byte)?;
        wire.push(byte[0]);
        if wire.len() > MAX_ENCODED_FRAME { return Err("oversized UART frame".into()); }
        if byte[0] == 0 { return Ok(wire); }
    }
}

// Only classifies old traffic for disposal. Never returns encoder data to the application.
fn looks_like_encoder(wire: &[u8]) -> bool {
    let Some(raw) = cobs_decode(&wire[..wire.len()-1]) else { return false; };
    let end = HEADER_SIZE + 12;
    if raw.len() != end+20 { return false; }
    let seq = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    raw[..HEADER_SIZE] == header(36,FLAG_AUTH_TAG,12,seq) &&
        &raw[HEADER_SIZE..HEADER_SIZE+4] == b"ENC1" &&
        raw[end+16..] == crc32c(&raw[..end+16]).to_le_bytes()
}

fn reply(file: &mut File, key: &[u8], seq: u32, payload_len: usize) -> Result<(Vec<u8>, Vec<u8>)> {
    let until = Instant::now() + Duration::from_secs(35);
    let mut discarded=0;
    loop {
        let wire=next_frame(file,until)?;
        if seq==1 && looks_like_encoder(&wire) {
            discarded+=1;
            if discarded==1 { println!("SYNC discarded old encoder traffic while waiting for CAPS"); }
            if discarded>=32 { return Err("continued encoder traffic without fresh CAPS".into()); }
            continue;
        }
        let payload=verified_payload(&wire,key,&header(2,FLAG_AUTH_TAG | FLAG_RESPONSE,payload_len,seq),payload_len)?;
        return Ok((wire,payload));
    }
}
fn verified_payload(wire: &[u8], key: &[u8], expected_header: &[u8], payload_len: usize) -> Result<Vec<u8>> {
    let raw = cobs_decode(&wire[..wire.len() - 1]).ok_or("invalid COBS")?;
    let end = HEADER_SIZE + payload_len;
    if raw.len() != end + 16 + 4
        || &raw[..HEADER_SIZE] != expected_header
        || raw[end + 16..] != crc32c(&raw[..end + 16]).to_le_bytes()
    {
        return Err("invalid reply framing".into());
    }
    mac(key, &[&raw[..end]])
        .verify_truncated_left(&raw[end..end + 16])
        .map_err(|_| "invalid reply MAC")?;
    Ok(raw[HEADER_SIZE..end].to_vec())
}
pub enum Decision {
    Ready([u8; 32], [u8; 32]),
    ImageMismatch([u8; 32]),
}

impl SerialLink {
    pub fn configure_bench_port(&self) -> Result<()> {
        use nix::sys::termios::*;
        let mut t = tcgetattr(&self.port)?;
        cfmakeraw(&mut t);
        t.input_flags.remove(InputFlags::IXON | InputFlags::IXOFF | InputFlags::IXANY);
        t.control_flags.remove(ControlFlags::CSIZE | ControlFlags::CSTOPB |
            ControlFlags::PARENB | ControlFlags::PARODD | ControlFlags::CRTSCTS | ControlFlags::HUPCL);
        t.control_flags.insert(ControlFlags::CS8 | ControlFlags::CLOCAL | ControlFlags::CREAD);
        cfsetspeed(&mut t,BaudRate::B115200)?;
        tcsetattr(&self.port,SetArg::TCSANOW,&t)?;
        let got=tcgetattr(&self.port)?;
        if cfgetispeed(&got)!=BaudRate::B115200 || cfgetospeed(&got)!=BaudRate::B115200 ||
            got.control_flags & ControlFlags::CSIZE != ControlFlags::CS8 ||
            got.control_flags.intersects(ControlFlags::CSTOPB | ControlFlags::PARENB |
                                        ControlFlags::CRTSCTS | ControlFlags::HUPCL) ||
            got.input_flags.intersects(InputFlags::IXON | InputFlags::IXOFF | InputFlags::IXANY) {
            return Err("UART configuration readback failed".into());
        }
        Ok(())
    }
    pub fn discard_old_uart_input(&self) -> Result<()> {
        use nix::sys::termios::{tcflush,FlushArg};
        tcflush(&self.port,FlushArg::TCIFLUSH)?;
        Ok(())
    }
    pub fn align_reopen(&mut self) -> Result<()> {
        // Start HELLO just after a report finishes if the prior session is still transmitting.
        self.discard_old_uart_input()?;
        println!("SYNC input flushed");
        let mut fds = [PollFd::new(self.port.as_fd(),PollFlags::POLLIN)];
        if poll(&mut fds,300u16)? != 0 {
            let until=Instant::now()+Duration::from_millis(250);
            let first=next_frame(&mut self.port,until)?;
            if !looks_like_encoder(&first) {
                // Opening a UART mid-frame is normal. Require a complete encoder frame next.
                let second=next_frame(&mut self.port,until)?;
                if !looks_like_encoder(&second) { return Err("could not align with previous encoder stream".into()); }
            }
            println!("SYNC observed end of encoder report before HELLO");
        } else {
            println!("SYNC quiet UART before HELLO");
        }
        // Close any partial input from the previous host, then start a new request.
        self.port.write_all(&[0])?;
        Ok(())
    }
    pub fn lab3_identify(&mut self, root: &[u8; 32], expected: &[u8; 32]) -> Result<Decision> {
        self.reset();
        let mut nonce = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let mut payload = nonce.to_vec();
        payload.extend(0x4b524231u32.to_le_bytes());
        payload.extend([0, 0, 0, 0, 1, 1, 192, 0]);
        let hello = request(1, &payload, root);
        self.port.write_all(&hello)?;
        let (caps_wire, caps) = reply(&mut self.port, root, 1, 94)?;
        let boot = &caps[36..40];
        let attempt = &caps[90..94];
        let peer_nonce = tag(root, &[b"R2CP-LAB3-MCU-NONCE", boot, attempt, &nonce]);
        if &caps[..4] != b"LAB3"
            || caps[4..20] != nonce
            || caps[20..36] != peer_nonce[..16]
            || boot == [0; 4]
            || attempt == [0; 4]
            || caps[40..44] != [0; 4]
            || caps[44..48] != 115200u32.to_le_bytes()
            || caps[48..52] != [192, 0, 255, 255]
            || caps[52..58] != [0, 0, 1, 0, 0, 0]
        {
            return Err("unexpected authenticated LAB3 capabilities".into());
        }
        let measured: [u8; 32] = caps[58..90].try_into()?;
        println!("CAPS LAB3 boot={} attempt={}",
            u32::from_le_bytes(boot.try_into()?), u32::from_le_bytes(attempt.try_into()?));
        if u32::from_le_bytes(boot.try_into()?) != 1 {
            return Err("Expected boot counter 1; keep the board powered".into());
        }
        if u32::from_le_bytes(attempt.try_into()?) <= 1 { return Err("Expected a later attempt on boot 1".into()); }
        if measured != *expected {
            return Ok(Decision::ImageMismatch(measured));
        }
        let prk = tag(&caps[4..36], &[root]);
        let up = tag(&prk, &[b"R2CP-SBC-TO-MCU-V1\x01"]);
        let down = tag(&prk, &[b"R2CP-MCU-TO-SBC-V1\x01"]);
        let mut transcript = Sha256::new();
        transcript.update(&hello);
        transcript.update(&caps_wire);
        let hash = transcript.finalize();
        self.port.write_all(&request(
            2,
            &[b"HFIN".as_slice(), hash.as_slice()].concat(),
            &up,
        ))?;
        let (_, finish) = reply(&mut self.port, &down, 2, 36)?;
        if finish[..4] != *b"MFIN" || finish[4..] != hash[..] {
            return Err("wrong mutual confirmation".into());
        }
        self.peer = Some(Peer {
            implementation_id: u32::from_le_bytes(*b"LAB3"),
            firmware_semver: 0x000100,
            maximum_frame: 192,
            agreed_major: 1,
        });
        self.fault = None;
        Ok(Decision::Ready(measured, down))
    }
    pub fn monitor_encoders(&mut self, key: &[u8; 32]) -> Result<()> {
        const FRESH_LIMIT: Duration = Duration::from_millis(250);
        let start = Instant::now();
        let mut last_seen: Option<Instant> = None;
        let mut previous_seq = 2;

        let mut wire = Vec::new();
        println!("FEEDBACK WAITING");
        loop {
            let mut fds = [PollFd::new(self.port.as_fd(), PollFlags::POLLIN)];
            let n = poll(&mut fds, 10u16)?;
            let now = Instant::now();
            if let Some(last) = last_seen {
                if now.duration_since(last) >= FRESH_LIMIT {
                    return Err("encoder receipt age reached 250 ms".into());
                }
            }
            if now.duration_since(start) > Duration::from_secs(75) {
                return Err("encoder test deadline expired".into());
            }
            if n == 0 { continue; }
            let mut bytes = [0;256];
            let count = match self.port.read(&mut bytes) {
                Err(e) if e.raw_os_error() == Some(nix::libc::EIO) => 0,
                other => other?,
            };
            if count == 0 {
                self.reset();
                if !wire.is_empty() { return Err("partial report at disconnect".into()); }
                return Err("early disconnect".into());
            }
            for &byte in &bytes[..count] {
                wire.push(byte);
                if wire.len() > MAX_ENCODED_FRAME { return Err("oversize encoder report".into()); }
                if byte != 0 { continue; }
                let raw = cobs_decode(&wire[..wire.len()-1]).ok_or("encoder framing")?;
                let seq = u32::from_le_bytes(raw.get(8..12).ok_or("short frame")?.try_into()?);
                let payload = verified_payload(&wire, key, &header(36, FLAG_AUTH_TAG, 12, seq), 12)?;
                wire.clear();
                if &payload[..4] != b"ENC1" { return Err("unknown diagnostic".into()); }
                if seq != previous_seq+1 { return Err("missing, duplicate or reordered sample".into()); }
                previous_seq = seq;
                let left = i32::from_le_bytes(payload[4..8].try_into()?);
                let right = i32::from_le_bytes(payload[8..12].try_into()?);
                let mode = if last_seen.is_none() { "ANCHOR" } else { "DELTA" };
                let received = Instant::now();
                println!("SAMPLE {} {} {} {} {}",seq-2, received.duration_since(start).as_micros(),left,right,mode);
                last_seen = Some(received);
                if seq==103 { return Ok(()); }
            }
        }
    }
}

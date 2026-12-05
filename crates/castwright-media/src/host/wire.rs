// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a source host and the engine say to each other over their `SOCK_SEQPACKET` socket
//! [R17]. Each read is one whole message: a fixed header, then a payload for the messages that
//! carry text (the source's settings, caps, why it failed).
//!
//! Host → engine: `Caps` when the frame format changes, `Frame` per DMA-BUF frame (the
//! buffer's fd rides along the first time that buffer is sent), `Ring` once per shared-memory
//! ring (with its memfd), `Slot` per frame copied into the ring, `Audio` per chunk of sound in
//! the mixer's format, `Token` when window capture gets a new restore token, and `Status` twice
//! a second.
//! Engine → host: `Config` first, then `ReleaseFrame` / `ReleaseSlot` as it lets frames go.
//! End-of-file either way means the other side has gone.

use castwright_core::unit::UnitHealth;

/// Bytes in a header.
pub const HEADER: usize = 80;
/// The largest message either side sends: a header and up to this much payload.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// A failure reason longer than this is cut short.
const MAX_REASON: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Kind {
    /// Engine → host, first: the source and caps as JSON.
    Config = 1,
    /// The frames that follow have these caps (payload: the caps as text).
    Caps = 2,
    /// A DMA-BUF frame. `id` names the buffer; its fd comes with the first frame using it.
    Frame = 3,
    /// A shared-memory ring: `id` slots of `size` bytes, generation `seq`. The memfd rides along.
    Ring = 4,
    /// A frame in ring slot `id` of generation `seq`, `size` bytes long.
    Slot = 5,
    /// Engine → host: done with buffer `id`.
    ReleaseFrame = 6,
    /// Engine → host: done with slot `id` of ring generation `seq`.
    ReleaseSlot = 7,
    /// How the source is doing: `id` is the state, `seq` the fps bits, the payload the reason.
    Status = 8,
    /// A window capture's new restore token (payload), for the engine to keep.
    Token = 9,
    /// Sound in the mixer's format (payload), `t_ready` when the host had it.
    Audio = 10,
}

impl Kind {
    fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::Config,
            2 => Self::Caps,
            3 => Self::Frame,
            4 => Self::Ring,
            5 => Self::Slot,
            6 => Self::ReleaseFrame,
            7 => Self::ReleaseSlot,
            8 => Self::Status,
            9 => Self::Token,
            10 => Self::Audio,
            _ => return None,
        })
    }
}

/// The fixed part of every message.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Header {
    pub kind: Kind,
    pub id: u32,
    pub seq: u64,
    /// CLOCK_MONOTONIC, in ns, when the host had the frame.
    pub t_ready: u64,
    pub width: u32,
    pub height: u32,
    /// The GStreamer video format of the frame's VideoMeta.
    pub format: u32,
    pub planes: u32,
    pub offsets: [u32; 4],
    pub strides: [i32; 4],
    pub size: u64,
}

impl Header {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            id: 0,
            seq: 0,
            t_ready: 0,
            width: 0,
            height: 0,
            format: 0,
            planes: 0,
            offsets: [0; 4],
            strides: [0; 4],
            size: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Message {
    pub fn new(header: Header) -> Self {
        Self {
            header,
            payload: Vec::new(),
        }
    }

    pub fn with_payload(kind: Kind, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            header: Header::new(kind),
            payload: payload.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let h = &self.header;
        let mut b = Vec::with_capacity(HEADER + self.payload.len());
        b.extend((h.kind as u32).to_le_bytes());
        b.extend(h.id.to_le_bytes());
        b.extend(h.seq.to_le_bytes());
        b.extend(h.t_ready.to_le_bytes());
        b.extend(h.width.to_le_bytes());
        b.extend(h.height.to_le_bytes());
        b.extend(h.format.to_le_bytes());
        b.extend(h.planes.to_le_bytes());
        h.offsets.iter().for_each(|v| b.extend(v.to_le_bytes()));
        h.strides.iter().for_each(|v| b.extend(v.to_le_bytes()));
        b.extend(h.size.to_le_bytes());
        debug_assert_eq!(b.len(), HEADER);
        b.extend(&self.payload);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < HEADER {
            return Err(format!(
                "a {}-byte message is shorter than a header",
                b.len()
            ));
        }
        let mut at = 0;
        let mut take = |n: usize| {
            let s = &b[at..at + n];
            at += n;
            s
        };
        let u32_ = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap());
        let u64_ = |s: &[u8]| u64::from_le_bytes(s.try_into().unwrap());
        let kind = u32_(take(4));
        let kind = Kind::from_u32(kind).ok_or(format!("unknown message kind {kind}"))?;
        let id = u32_(take(4));
        let seq = u64_(take(8));
        let t_ready = u64_(take(8));
        let width = u32_(take(4));
        let height = u32_(take(4));
        let format = u32_(take(4));
        let planes = u32_(take(4));
        let mut offsets = [0; 4];
        for o in &mut offsets {
            *o = u32_(take(4));
        }
        let mut strides = [0; 4];
        for s in &mut strides {
            *s = i32::from_le_bytes(take(4).try_into().unwrap());
        }
        let size = u64_(take(8));
        Ok(Self {
            header: Header {
                kind,
                id,
                seq,
                t_ready,
                width,
                height,
                format,
                planes,
                offsets,
                strides,
                size,
            },
            payload: b[HEADER..].to_vec(),
        })
    }
}

/// A `Status` message for `health`.
pub fn status(health: &UnitHealth) -> Message {
    let mut m = Message::new(Header::new(Kind::Status));
    match health {
        UnitHealth::Starting => m.header.id = 0,
        UnitHealth::Live { fps: None } => m.header.id = 1,
        UnitHealth::Live { fps: Some(f) } => {
            m.header.id = 2;
            m.header.seq = u64::from(f.to_bits());
        }
        UnitHealth::Stalled => m.header.id = 3,
        UnitHealth::Failed(why) => {
            m.header.id = 4;
            let mut end = why.len().min(MAX_REASON);
            while !why.is_char_boundary(end) {
                end -= 1;
            }
            m.payload = why.as_bytes()[..end].to_vec();
        }
    }
    m
}

/// The health a `Status` message reports.
pub fn health(m: &Message) -> Result<UnitHealth, String> {
    Ok(match m.header.id {
        0 => UnitHealth::Starting,
        1 => UnitHealth::Live { fps: None },
        2 => UnitHealth::Live {
            fps: Some(f32::from_bits(m.header.seq as u32)),
        },
        3 => UnitHealth::Stalled,
        4 => UnitHealth::Failed(String::from_utf8_lossy(&m.payload).into_owned()),
        n => return Err(format!("unknown status {n}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_header_survives_the_trip() {
        let mut h = Header::new(Kind::Frame);
        h.id = 6;
        h.seq = 1 << 40;
        h.t_ready = 123_456_789;
        h.width = 1920;
        h.height = 1080;
        h.format = 23;
        h.planes = 2;
        h.offsets = [0, 2_088_960, 0, 0];
        h.strides = [1920, 1920, 0, -1];
        h.size = 3_133_440;
        let m = Message::new(h);
        let b = m.encode();
        assert_eq!(b.len(), HEADER);
        assert_eq!(Message::decode(&b).unwrap(), m);
    }

    #[test]
    fn payloads_come_through_and_junk_is_refused() {
        let m = Message::with_payload(Kind::Caps, "video/x-raw, format=(string)BGRA");
        assert_eq!(Message::decode(&m.encode()).unwrap(), m);
        assert!(Message::decode(&[0; 10]).is_err());
        let mut b = m.encode();
        b[0] = 99;
        assert!(Message::decode(&b).unwrap_err().contains("kind 99"));
    }

    #[test]
    fn every_health_is_reported_as_it_was() {
        for h in [
            UnitHealth::Starting,
            UnitHealth::Live { fps: None },
            UnitHealth::Live { fps: Some(29.97) },
            UnitHealth::Stalled,
            UnitHealth::Failed("the camera went away".into()),
        ] {
            let m = Message::decode(&status(&h).encode()).unwrap();
            assert_eq!(health(&m).unwrap(), h);
        }
    }

    #[test]
    fn a_long_reason_is_cut_on_a_character_boundary() {
        let why = "é".repeat(MAX_REASON);
        let UnitHealth::Failed(got) = health(&status(&UnitHealth::Failed(why))).unwrap() else {
            panic!("not failed");
        };
        assert!(got.len() <= MAX_REASON && got.chars().all(|c| c == 'é'));
    }
}

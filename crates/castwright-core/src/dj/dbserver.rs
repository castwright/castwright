// SPDX-License-Identifier: AGPL-3.0-or-later
//! The players' dbserver (#685): asking a player for a rekordbox track's title and artist.
//! Bytes only; the engine owns the TCP connection.
//!
//! From Deep Symmetry's analysis (`track_metadata.html`):
//! 1. Connect to TCP 12523 and send [`PORT_QUERY`] (`00 00 00 0f` + `RemoteDBServer\0`). The
//!    player answers with two bytes, the dbserver's port (always 1051 so far). Close that one.
//! 2. Connect to that port and send the greeting, a 4-byte number field of 1; it's echoed.
//! 3. Setup ([`setup`]): type `0000`, transaction `fffffffe`, one argument: the asking
//!    player's number, which must be 1–4. Answered by type `4000`.
//! 4. Metadata ([`metadata_request`]): type `2002`, arguments DMST (asking player, menu `01`,
//!    slot, track type) and the rekordbox id. Answered by `4000` with the item count in its
//!    second argument.
//! 5. Render ([`render_request`]): type `3000`, six arguments (DMST, offset 0, limit n, 0, n,
//!    0). Answered by a header (`4001`), one item (`4101`) per line and a footer (`4201`).
//!    An item's 7th argument is its type: `0004` the title (label in the 4th argument),
//!    `0007` the artist.
//!
//! Fields: `0f`/`10`/`11` numbers of 1, 2 and 4 bytes; `14` a blob (4-byte length, then the
//! bytes); `26` a string (4-byte length in UTF-16 units, NUL included, then UTF-16BE). A
//! message: magic `872349ae`, transaction id, type (2 bytes), argument count (1 byte), a
//! 12-byte blob of argument tags (`06` number, `02` string, `03` blob), then the arguments.

/// The port that answers with the dbserver's port.
pub const QUERY_PORT: u16 = 12523;
/// What to send to [`QUERY_PORT`].
pub const PORT_QUERY: &[u8] = b"\x00\x00\x00\x0fRemoteDBServer\x00";
/// Every message's first field.
pub const MAGIC: u32 = 0x8723_49ae;
/// The setup message's transaction id.
pub const SETUP_TX: u32 = 0xffff_fffe;

pub mod kind {
    pub const SETUP: u16 = 0x0000;
    pub const METADATA: u16 = 0x2002;
    pub const RENDER: u16 = 0x3000;
    pub const AVAILABLE: u16 = 0x4000;
    pub const MENU_HEADER: u16 = 0x4001;
    pub const MENU_ITEM: u16 = 0x4101;
    pub const MENU_FOOTER: u16 = 0x4201;
}

/// Menu item types (the 7th argument of a `4101`, low 16 bits).
pub mod item {
    pub const TITLE: u32 = 0x0004;
    pub const ARTIST: u32 = 0x0007;
}

/// One field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    U8(u8),
    U16(u16),
    U32(u32),
    Blob(Vec<u8>),
    Str(String),
}

impl Field {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Field::U8(n) => {
                out.push(0x0f);
                out.push(*n);
            }
            Field::U16(n) => {
                out.push(0x10);
                out.extend_from_slice(&n.to_be_bytes());
            }
            Field::U32(n) => {
                out.push(0x11);
                out.extend_from_slice(&n.to_be_bytes());
            }
            Field::Blob(b) => {
                out.push(0x14);
                out.extend_from_slice(&(b.len() as u32).to_be_bytes());
                out.extend_from_slice(b);
            }
            Field::Str(s) => {
                let units: Vec<u16> = s.encode_utf16().chain([0]).collect();
                out.push(0x26);
                out.extend_from_slice(&(units.len() as u32).to_be_bytes());
                for u in units {
                    out.extend_from_slice(&u.to_be_bytes());
                }
            }
        }
    }

    /// The tag this field has in a message's tag list.
    fn tag(&self) -> u8 {
        match self {
            Field::Str(_) => 0x02,
            Field::Blob(_) => 0x03,
            _ => 0x06,
        }
    }

    pub fn number(&self) -> Option<u32> {
        match self {
            Field::U8(n) => Some(*n as u32),
            Field::U16(n) => Some(*n as u32),
            Field::U32(n) => Some(*n),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Field::Str(s) => Some(s),
            _ => None,
        }
    }

    /// One field from the front of `b`: `Ok(None)` when `b` ends before it does.
    pub fn decode(b: &[u8]) -> Result<Option<(Field, usize)>, String> {
        let Some(&tag) = b.first() else {
            return Ok(None);
        };
        let need = |n: usize| b.len() > n;
        Ok(Some(match tag {
            0x0f if need(1) => (Field::U8(b[1]), 2),
            0x10 if need(2) => (Field::U16(u16::from_be_bytes([b[1], b[2]])), 3),
            0x11 if need(4) => (Field::U32(u32::from_be_bytes([b[1], b[2], b[3], b[4]])), 5),
            0x14 | 0x26 if need(4) => {
                let n = u32::from_be_bytes([b[1], b[2], b[3], b[4]]) as usize;
                let bytes = if tag == 0x26 { n * 2 } else { n };
                if bytes > 1 << 20 {
                    return Err(format!("a field of {bytes} bytes"));
                }
                if b.len() < 5 + bytes {
                    return Ok(None);
                }
                let body = &b[5..5 + bytes];
                let f = if tag == 0x14 {
                    Field::Blob(body.to_vec())
                } else {
                    let units: Vec<u16> = body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes(*c))
                        .take_while(|&u| u != 0)
                        .collect();
                    Field::Str(String::from_utf16_lossy(&units))
                };
                (f, 5 + bytes)
            }
            0x0f | 0x10 | 0x11 | 0x14 | 0x26 => return Ok(None),
            t => return Err(format!("unknown field tag {t:#04x}")),
        }))
    }
}

/// A dbserver message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub tx: u32,
    pub kind: u16,
    pub args: Vec<Field>,
}

impl Message {
    pub fn new(tx: u32, kind: u16, args: Vec<Field>) -> Self {
        Self { tx, kind, args }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        Field::U32(MAGIC).encode(&mut out);
        Field::U32(self.tx).encode(&mut out);
        Field::U16(self.kind).encode(&mut out);
        Field::U8(self.args.len() as u8).encode(&mut out);
        let mut tags = [0u8; 12];
        for (t, a) in tags.iter_mut().zip(&self.args) {
            *t = a.tag();
        }
        Field::Blob(tags.to_vec()).encode(&mut out);
        for a in &self.args {
            a.encode(&mut out);
        }
        out
    }

    /// One message from the front of `b`: `Ok(None)` while more bytes are needed.
    pub fn decode(b: &[u8]) -> Result<Option<(Message, usize)>, String> {
        let mut at = 0;
        let mut next = |b: &[u8]| -> Result<Option<Field>, String> {
            match Field::decode(&b[at..])? {
                Some((f, n)) => {
                    at += n;
                    Ok(Some(f))
                }
                None => Ok(None),
            }
        };
        macro_rules! field {
            () => {
                match next(b)? {
                    Some(f) => f,
                    None => return Ok(None),
                }
            };
        }
        if field!() != Field::U32(MAGIC) {
            return Err("not a dbserver message (bad magic)".into());
        }
        let Field::U32(tx) = field!() else {
            return Err("bad transaction id".into());
        };
        let Field::U16(kind) = field!() else {
            return Err("bad message type".into());
        };
        let Field::U8(count) = field!() else {
            return Err("bad argument count".into());
        };
        let Field::Blob(_tags) = field!() else {
            return Err("bad argument tags".into());
        };
        let mut args = Vec::with_capacity(count as usize);
        for _ in 0..count {
            args.push(field!());
        }
        Ok(Some((Message { tx, kind, args }, at)))
    }
}

/// The greeting: a number field of 1, echoed back.
pub fn greeting() -> Vec<u8> {
    let mut out = Vec::new();
    Field::U32(1).encode(&mut out);
    out
}

/// The setup message, asking as player `asking` (1–4).
pub fn setup(asking: u8) -> Message {
    Message::new(SETUP_TX, kind::SETUP, vec![Field::U32(asking as u32)])
}

/// DMST: asking player, menu (`01`, the main menu), slot, track type.
pub fn dmst(asking: u8, slot: u8, track_type: u8) -> u32 {
    u32::from_be_bytes([asking, 0x01, slot, track_type])
}

pub fn metadata_request(tx: u32, asking: u8, slot: u8, track_type: u8, id: u32) -> Message {
    Message::new(
        tx,
        kind::METADATA,
        vec![Field::U32(dmst(asking, slot, track_type)), Field::U32(id)],
    )
}

pub fn render_request(tx: u32, asking: u8, slot: u8, track_type: u8, count: u32) -> Message {
    let n = |v| Field::U32(v);
    Message::new(
        tx,
        kind::RENDER,
        vec![
            n(dmst(asking, slot, track_type)),
            n(0),
            n(count),
            n(0),
            n(count),
            n(0),
        ],
    )
}

/// How many items a `4000` answer says there are.
pub fn available_count(m: &Message) -> Option<u32> {
    (m.kind == kind::AVAILABLE)
        .then(|| m.args.get(1).and_then(Field::number))
        .flatten()
}

/// Title and artist from a render's items. Either can be missing (an untagged file).
pub fn title_artist(items: &[Message]) -> (Option<String>, Option<String>) {
    let mut title = None;
    let mut artist = None;
    for m in items.iter().filter(|m| m.kind == kind::MENU_ITEM) {
        let ty = m.args.get(6).and_then(Field::number).map(|t| t & 0xffff);
        let label = m
            .args
            .get(3)
            .and_then(Field::text)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        match ty {
            Some(item::TITLE) if title.is_none() => title = label,
            Some(item::ARTIST) if artist.is_none() => artist = label,
            _ => {}
        }
    }
    (title, artist)
}

/// Which player number to ask as. Players only answer 1–4: `ours` if it's one of those, else
/// one no device is using, else a real player's that isn't `target` (beat-link's
/// `chooseAskingPlayerNumber`). `None` when there's nothing to use.
pub fn asking_number(ours: u8, target: u8, seen: &[u8]) -> Option<u8> {
    if (1..=4).contains(&ours) {
        return Some(ours);
    }
    (1..=4)
        .find(|n| !seen.contains(n))
        .or_else(|| (1..=4).find(|n| *n != target && seen.contains(n)))
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pro DJ Link UDP packets (#685): reading the ones a now-playing listener needs, and building
//! the keep-alive that announces it as a player.
//!
//! Layouts are from Deep Symmetry's protocol analysis (dysentery, "DJ Link Ecosystem
//! Analysis": `startup.html`, `beats.html`, `vcdj.html`) and beat-link's `VirtualCdj`. Every
//! packet starts with the ten bytes `Qspt1WmJOL` and a type byte at `0x0a`. Packets on port
//! 50000 have one more `00` before the device name (so it starts at `0x0c`); those on 50001
//! and 50002 start the name at `0x0b`. Names are 20 bytes, `00`-padded. Numbers are big-endian.
//!
//! What's read:
//! - **Keep-alive** (50000, type `06`, `0x36` bytes): a device's number (`0x24`), kind
//!   (`0x25`: `01` a player, `02` a mixer, `03` rekordbox), MAC (`0x26`) and IP (`0x2c`).
//! - **Beat** (50001, type `28`, `0x60` bytes): device (`0x21`), pitch (`0x55`, 3 bytes), BPM ×
//!   100 (`0x5a`), beat in the bar (`0x5c`). Only for the log; status packets carry the same.
//! - **CDJ status** (50002, type `0a`, `0xd0`…`0x200` bytes by model): device (`0x21`), the
//!   track's source player (`0x28`), slot (`0x29`), track type (`0x2a`), rekordbox id (`0x2c`),
//!   play state (`0x7b`), flags (`0x89`: play `0x40`, master `0x20`, sync `0x10`, on air
//!   `0x08`), pitch (`0x8c`), BPM × 100 (`0x92`, `ffff` with no track), beat (`0xa0`).
//!
//! Anything shorter than its layout, or with the wrong magic, is `None`, never a panic.

use std::net::Ipv4Addr;

/// The bytes every Pro DJ Link packet starts with.
pub const MAGIC: &[u8; 10] = b"Qspt1WmJOL";
/// Keep-alives and device announcements.
pub const ANNOUNCE_PORT: u16 = 50000;
/// Beats, broadcast by every playing player.
pub const BEAT_PORT: u16 = 50001;
/// Status packets, sent to every device that announced itself.
pub const STATUS_PORT: u16 = 50002;
/// A pitch of 0 %: pitch fields are `0x100000` at normal speed, `0` at -100 %, `0x200000` at
/// +100 %.
pub const PITCH_NORMAL: u32 = 0x10_0000;
/// The keep-alive's length.
pub const KEEPALIVE_LEN: usize = 0x36;

/// The CDJ status flags byte (`0x89`).
pub mod flags {
    pub const PLAY: u8 = 0x40;
    pub const MASTER: u8 = 0x20;
    pub const SYNC: u8 = 0x10;
    pub const ON_AIR: u8 = 0x08;
}

/// Where a loaded track lives (`Sr`, `0x29`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    None,
    Cd,
    Sd,
    Usb,
    /// A rekordbox laptop's collection.
    Collection,
    /// Streaming Direct Play, Beatport LINK, anything else.
    Other(u8),
}

impl Slot {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0 => Slot::None,
            1 => Slot::Cd,
            2 => Slot::Sd,
            3 => Slot::Usb,
            4 => Slot::Collection,
            n => Slot::Other(n),
        }
    }

    pub fn byte(self) -> u8 {
        match self {
            Slot::None => 0,
            Slot::Cd => 1,
            Slot::Sd => 2,
            Slot::Usb => 3,
            Slot::Collection => 4,
            Slot::Other(n) => n,
        }
    }
}

/// What kind of track is loaded (`Tr`, `0x2a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackType {
    None,
    /// Analysed by rekordbox: the dbserver has its title and artist.
    Rekordbox,
    Unanalyzed,
    AudioCd,
    Other(u8),
}

impl TrackType {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0 => TrackType::None,
            1 => TrackType::Rekordbox,
            2 => TrackType::Unanalyzed,
            5 => TrackType::AudioCd,
            n => TrackType::Other(n),
        }
    }

    pub fn byte(self) -> u8 {
        match self {
            TrackType::None => 0,
            TrackType::Rekordbox => 1,
            TrackType::Unanalyzed => 2,
            TrackType::AudioCd => 5,
            TrackType::Other(n) => n,
        }
    }
}

/// The track a player has loaded: enough to ask the source player's dbserver about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
pub struct TrackRef {
    /// The player whose media the track came from (`Dr`). Not always the deck playing it:
    /// a deck can play from another player's USB.
    pub player: u8,
    pub slot: Slot,
    pub kind: TrackType,
    /// The rekordbox id (`0x2c`), the key the dbserver looks it up by.
    pub id: u32,
}

/// A device's keep-alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepAlive {
    pub name: String,
    pub device: u8,
    /// `0x25`: `1` a player, `2` a mixer, `3` rekordbox.
    pub kind: u8,
    pub mac: [u8; 6],
    pub ip: Ipv4Addr,
}

/// A beat packet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Beat {
    pub device: u8,
    /// The track's BPM, before pitch.
    pub bpm: Option<f64>,
    pub pitch: u32,
    /// 1–4.
    pub beat_in_bar: u8,
}

/// A CDJ status packet: what a player is doing.
#[derive(Debug, Clone, PartialEq)]
pub struct CdjStatus {
    pub name: String,
    pub device: u8,
    /// `None` when nothing is loaded.
    pub track: Option<TrackRef>,
    /// `P1` (`0x7b`): `03` playing, `05`/`06` paused, `09` searching, `11` at the end…
    pub play_state: u8,
    pub flags: u8,
    /// `Pitch1` (`0x8c`): [`PITCH_NORMAL`] is 0 %.
    pub pitch: u32,
    /// The track's BPM before pitch; `None` with no track (`ffff`).
    pub bpm: Option<f64>,
    /// The beat counter; `None` when it isn't known (`ffffffff`).
    pub beat: Option<u32>,
}

impl CdjStatus {
    pub fn playing(&self) -> bool {
        self.flags & flags::PLAY != 0
    }
    pub fn master(&self) -> bool {
        self.flags & flags::MASTER != 0
    }
    pub fn on_air(&self) -> bool {
        self.flags & flags::ON_AIR != 0
    }
    pub fn synced(&self) -> bool {
        self.flags & flags::SYNC != 0
    }

    /// The pitch as a percentage: `0.0` at normal speed.
    pub fn pitch_percent(&self) -> f64 {
        pitch_percent(self.pitch)
    }

    /// The BPM heard: the track's, with the pitch on it. Rounded to a tenth.
    pub fn effective_bpm(&self) -> Option<f64> {
        let bpm = self.bpm? * self.pitch as f64 / PITCH_NORMAL as f64;
        Some((bpm * 10.0).round() / 10.0)
    }
}

/// A pitch field as a percentage.
pub fn pitch_percent(pitch: u32) -> f64 {
    (pitch as f64 - PITCH_NORMAL as f64) * 100.0 / PITCH_NORMAL as f64
}

/// A packet this listener reads.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    KeepAlive(KeepAlive),
    Beat(Beat),
    Status(CdjStatus),
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u24_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([0, b[at], b[at + 1], b[at + 2]])
}

fn name_at(b: &[u8], at: usize) -> String {
    let raw = &b[at..at + 20];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

fn bpm(raw: u16) -> Option<f64> {
    (raw != 0xffff).then_some(raw as f64 / 100.0)
}

/// Reads a packet that arrived on `port`. `None` for anything this listener doesn't read
/// (other packet types, other ports) or anything too short for its layout.
pub fn parse(port: u16, b: &[u8]) -> Option<Packet> {
    if b.len() < 0x0b || &b[..10] != MAGIC {
        return None;
    }
    match (port, b[0x0a]) {
        (ANNOUNCE_PORT, 0x06) if b.len() >= KEEPALIVE_LEN => {
            let mut mac = [0; 6];
            mac.copy_from_slice(&b[0x26..0x2c]);
            Some(Packet::KeepAlive(KeepAlive {
                name: name_at(b, 0x0c),
                device: b[0x24],
                kind: b[0x25],
                mac,
                ip: Ipv4Addr::new(b[0x2c], b[0x2d], b[0x2e], b[0x2f]),
            }))
        }
        (BEAT_PORT, 0x28) if b.len() >= 0x60 => Some(Packet::Beat(Beat {
            device: b[0x21],
            pitch: u24_at(b, 0x55),
            bpm: bpm(u16_at(b, 0x5a)),
            beat_in_bar: b[0x5c],
        })),
        // The smallest CDJ status is the older players' 0xd0 bytes.
        (STATUS_PORT, 0x0a) if b.len() >= 0xd0 => {
            let kind = TrackType::from_byte(b[0x2a]);
            let slot = Slot::from_byte(b[0x29]);
            let track = (b[0x28] != 0 && kind != TrackType::None).then(|| TrackRef {
                player: b[0x28],
                slot,
                kind,
                id: u32_at(b, 0x2c),
            });
            let beat = u32_at(b, 0xa0);
            Some(Packet::Status(CdjStatus {
                name: name_at(b, 0x0b),
                device: b[0x21],
                track,
                play_state: b[0x7b],
                flags: b[0x89],
                pitch: u32_at(b, 0x8c),
                bpm: bpm(u16_at(b, 0x92)),
                beat: (beat != 0xffff_ffff).then_some(beat),
            }))
        }
        _ => None,
    }
}

/// The keep-alive that announces this listener as player `device` (beat-link's layout): name
/// at `0x0c`, `01 02` at `0x20`, length `0x36`, the device number, `01` (a player), MAC, IP,
/// a peer count of 1 and `01` at `0x34`. Broadcast to port 50000 about every 1.5 s; players
/// then send their status packets to this address's port 50002.
pub fn keepalive(name: &str, device: u8, mac: [u8; 6], ip: Ipv4Addr) -> [u8; KEEPALIVE_LEN] {
    let mut b = [0u8; KEEPALIVE_LEN];
    b[..10].copy_from_slice(MAGIC);
    b[0x0a] = 0x06;
    let n = name.as_bytes();
    let len = n.len().min(20);
    b[0x0c..0x0c + len].copy_from_slice(&n[..len]);
    b[0x20] = 0x01;
    b[0x21] = 0x02;
    b[0x22..0x24].copy_from_slice(&(KEEPALIVE_LEN as u16).to_be_bytes());
    b[0x24] = device;
    b[0x25] = 0x01;
    b[0x26..0x2c].copy_from_slice(&mac);
    b[0x2c..0x30].copy_from_slice(&ip.octets());
    b[0x30] = 0x01;
    b[0x34] = 0x01;
    b
}

/// A MAC for the keep-alive when the config doesn't give one: locally administered
/// (`02:00:` and the IP), so it can't be anyone's real card.
pub fn mac_for(ip: Ipv4Addr) -> [u8; 6] {
    let o = ip.octets();
    [0x02, 0x00, o[0], o[1], o[2], o[3]]
}

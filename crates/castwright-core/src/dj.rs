// SPDX-License-Identifier: AGPL-3.0-or-later
//! DJ streams (#685): what's playing on the CDJs, read over Pro DJ Link.
//!
//! No network code here. The engine binds the UDP ports, announces itself as a player and
//! talks to the players' dbserver; this module reads the packets ([`packets`]), builds and
//! reads the dbserver's messages ([`dbserver`]) and holds the rules:
//!
//! - **Which deck is now playing** ([`pick`]), the way beat-link's users do it: a deck that's
//!   playing a track and on air, the tempo master first. With no DJM telling the players
//!   what's on air, no deck has the on-air flag; then any playing deck counts. With no master
//!   among them, the deck already picked stays, else the lowest-numbered one.
//! - **Title and artist** come from the dbserver of the player whose media the track is on,
//!   through [`Metadata`]: the engine's is the real dbserver, the tests use [`FakeMetadata`].
//!   A track the dbserver can't name (an unanalysed file, a CD) is `Unknown track`.
//! - **The tracklist** ([`Tracklist`]): a track joins once it has been now playing for
//!   `[dj] min_play_secs` (a cue check on the headphones never gets there), at the time it
//!   started. The same track again later is a new line: it was played twice.
//! - **`!id`** ([`Ids`]) answers with the track now playing, once per cooldown per platform
//!   (moderators and the broadcaster skip it), only on a DJ stream.
//! - **The gate** ([`DjConfig::runs_for`]): `[dj] enabled`, and the stream's title has
//!   `title_keyword` (`DJ` by default) as a whole word, case and all. A title with the bench
//!   keyword (`BENCH`) never runs it, even if it also says DJ.

pub mod dbserver;
pub mod packets;

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::bench::{Reply, message_text, title_allows};
use crate::chat::{ChatMessage, Kind, Platform};
use packets::{CdjStatus, TrackRef, TrackType};

/// How a track with no title reads.
pub const UNKNOWN: &str = "Unknown track";
/// How long a deck stays in the table with no status packet.
pub const DECK_TIMEOUT_MS: u64 = 5_000;

/// `[dj]` in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DjConfig {
    /// Whether the engine listens for the CDJs at all. Off by default: it binds UDP 50000–50002.
    pub enabled: bool,
    /// The word a stream's title must have, as a whole word, case and all. Empty: any title.
    pub title_keyword: String,
    /// The IPv4 address of this machine on the CDJs' network. Empty: the address that reaches
    /// the first player heard.
    pub interface: String,
    /// Where keep-alives go. Empty: the interface's /24 broadcast (`169.254.255.255` on a
    /// link-local address).
    pub broadcast: String,
    /// The MAC the keep-alive gives, `aa:bb:cc:dd:ee:ff`. Empty: a locally administered one
    /// made from the address.
    pub mac: String,
    /// The player number this listener announces as. 5–15 keeps clear of the four decks; a
    /// CDJ-3000 setup with six players wants 7 or more.
    pub player_number: u8,
    /// Seconds a track must be now playing before it joins the tracklist.
    pub min_play_secs: u64,
    /// Seconds between `!id` answers on the same platform.
    pub cooldown_secs: u64,
}

impl Default for DjConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            title_keyword: "DJ".into(),
            interface: String::new(),
            broadcast: String::new(),
            mac: String::new(),
            player_number: 7,
            min_play_secs: 30,
            cooldown_secs: 20,
        }
    }
}

impl DjConfig {
    /// From the config's top-level tables. A bad `[dj]` is a problem and leaves the defaults
    /// (off).
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let Some(v) = extra.get("dj") else {
            return (Self::default(), Vec::new());
        };
        match v.clone().try_into::<DjConfig>() {
            Ok(c) => match c.check() {
                Ok(()) => (c, Vec::new()),
                Err(e) => (
                    Self::default(),
                    vec![format!("[dj] {e}; DJ streams are off")],
                ),
            },
            Err(e) => (
                Self::default(),
                vec![format!("[dj] {}; DJ streams are off", e.message())],
            ),
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.title_keyword.chars().count() > 30 {
            return Err("`title_keyword` is at most 30 characters".into());
        }
        if !(1..=127).contains(&self.player_number) {
            return Err("`player_number` is 1–127".into());
        }
        if self.cooldown_secs > 3600 || self.min_play_secs > 3600 {
            return Err("`cooldown_secs` and `min_play_secs` are at most 3600".into());
        }
        self.interface_ip()?;
        self.broadcast_ip()?;
        self.mac_bytes()?;
        Ok(())
    }

    pub fn interface_ip(&self) -> Result<Option<Ipv4Addr>, String> {
        parse_ip("interface", &self.interface)
    }

    pub fn broadcast_ip(&self) -> Result<Option<Ipv4Addr>, String> {
        parse_ip("broadcast", &self.broadcast)
    }

    pub fn mac_bytes(&self) -> Result<Option<[u8; 6]>, String> {
        let s = self.mac.trim();
        if s.is_empty() {
            return Ok(None);
        }
        let parts: Vec<_> = s.split([':', '-']).collect();
        let bad = || format!("`mac` = {s:?} isn't six hex bytes");
        if parts.len() != 6 {
            return Err(bad());
        }
        let mut out = [0; 6];
        for (o, p) in out.iter_mut().zip(parts) {
            *o = u8::from_str_radix(p, 16).map_err(|_| bad())?;
        }
        Ok(Some(out))
    }

    /// Whether the listener runs on a stream titled `title`: on, the DJ keyword there, and
    /// not a bench stream (`bench_keyword` as a whole word). No title: no.
    pub fn runs_for(&self, title: Option<&str>, bench_keyword: &str) -> bool {
        let Some(t) = title else { return false };
        self.enabled
            && title_allows(&self.title_keyword, t)
            && !(!bench_keyword.is_empty() && title_allows(bench_keyword, t))
    }
}

fn parse_ip(name: &str, s: &str) -> Result<Option<Ipv4Addr>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse()
        .map(Some)
        .map_err(|_| format!("`{name}` = {s:?} isn't an IPv4 address"))
}

/// Where keep-alives go from `ip`: `169.254.255.255` on link-local, else the /24's broadcast.
pub fn default_broadcast(ip: Ipv4Addr) -> Ipv4Addr {
    let o = ip.octets();
    if o[0] == 169 && o[1] == 254 {
        Ipv4Addr::new(169, 254, 255, 255)
    } else {
        Ipv4Addr::new(o[0], o[1], o[2], 255)
    }
}

// ---- decks ------------------------------------------------------------------------------

/// What one deck is doing, from its last status packet.
#[derive(Debug, Clone, PartialEq)]
pub struct Deck {
    pub status: CdjStatus,
    pub seen_ms: u64,
}

/// Every player heard from, by device number, and their addresses from keep-alives.
#[derive(Debug, Default, Clone)]
pub struct Decks {
    decks: BTreeMap<u8, Deck>,
    addrs: BTreeMap<u8, (Ipv4Addr, u64)>,
}

impl Decks {
    pub fn status(&mut self, s: CdjStatus, now_ms: u64) {
        self.decks.insert(
            s.device,
            Deck {
                status: s,
                seen_ms: now_ms,
            },
        );
    }

    /// A keep-alive: where device `device` is.
    pub fn address(&mut self, device: u8, ip: Ipv4Addr, now_ms: u64) {
        self.addrs.insert(device, (ip, now_ms));
    }

    pub fn ip(&self, device: u8) -> Option<Ipv4Addr> {
        self.addrs.get(&device).map(|(ip, _)| *ip)
    }

    /// Device numbers heard from, keep-alives included.
    pub fn seen(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self
            .decks
            .keys()
            .chain(self.addrs.keys())
            .copied()
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Drops what's gone quiet for [`DECK_TIMEOUT_MS`].
    pub fn expire(&mut self, now_ms: u64) {
        self.decks
            .retain(|_, d| now_ms.saturating_sub(d.seen_ms) < DECK_TIMEOUT_MS);
        self.addrs
            .retain(|_, (_, at)| now_ms.saturating_sub(*at) < DECK_TIMEOUT_MS * 2);
    }

    pub fn get(&self, device: u8) -> Option<&Deck> {
        self.decks.get(&device)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Deck> {
        self.decks.values()
    }
}

/// The deck now playing (see the module docs), given the one picked last time.
pub fn pick(decks: &Decks, current: Option<u8>) -> Option<u8> {
    let playing: Vec<&CdjStatus> = decks
        .iter()
        .map(|d| &d.status)
        .filter(|s| s.playing() && s.track.is_some())
        .collect();
    let any_on_air = decks.iter().any(|d| d.status.on_air());
    let candidates: Vec<&CdjStatus> = playing
        .into_iter()
        .filter(|s| !any_on_air || s.on_air())
        .collect();
    if let Some(m) = candidates.iter().find(|s| s.master()) {
        return Some(m.device);
    }
    if let Some(c) = current
        && candidates.iter().any(|s| s.device == c)
    {
        return Some(c);
    }
    candidates.iter().map(|s| s.device).min()
}

// ---- metadata ---------------------------------------------------------------------------

/// A track's title and artist.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
}

/// Asks for a track's title and artist. The engine's asks the source player's dbserver.
pub trait Metadata: Send + Sync {
    /// `ip` is the source player's address; `asking` the player number to ask as.
    fn lookup(&self, track: &TrackRef, ip: Ipv4Addr, asking: u8) -> Result<TrackInfo, String>;
}

/// A [`Metadata`] from a table, for the tests and for a dry run with no players.
#[derive(Debug, Default, Clone)]
pub struct FakeMetadata {
    pub tracks: HashMap<(u8, u32), TrackInfo>,
}

impl FakeMetadata {
    pub fn with(mut self, player: u8, id: u32, title: &str, artist: &str) -> Self {
        self.tracks.insert(
            (player, id),
            TrackInfo {
                title: Some(title.into()),
                artist: Some(artist.into()),
            },
        );
        self
    }
}

impl Metadata for FakeMetadata {
    fn lookup(&self, track: &TrackRef, _ip: Ipv4Addr, _asking: u8) -> Result<TrackInfo, String> {
        self.tracks
            .get(&(track.player, track.id))
            .cloned()
            .ok_or_else(|| format!("no track {} on player {}", track.id, track.player))
    }
}

/// Whether a dbserver can name `track`: a rekordbox-analysed track on a player's SD or USB,
/// or a rekordbox collection.
pub fn has_metadata(track: &TrackRef) -> bool {
    track.kind == TrackType::Rekordbox
}

// ---- now playing ------------------------------------------------------------------------

/// What's playing, for the overlay keys, `!id` and the tracklist.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NowPlaying {
    pub deck: u8,
    pub track: TrackRef,
    pub title: Option<String>,
    pub artist: Option<String>,
    /// The BPM heard, pitch included.
    pub bpm: Option<f64>,
    pub pitch_percent: f64,
    pub master: bool,
    pub on_air: bool,
}

impl NowPlaying {
    pub fn from_status(s: &CdjStatus, track: TrackRef, info: &TrackInfo) -> Self {
        Self {
            deck: s.device,
            track,
            title: info.title.clone(),
            artist: info.artist.clone(),
            bpm: s.effective_bpm(),
            pitch_percent: (s.pitch_percent() * 100.0).round() / 100.0,
            master: s.master(),
            on_air: s.on_air(),
        }
    }

    /// `Artist – Title`, `Title`, or [`UNKNOWN`].
    pub fn line(&self) -> String {
        line(self.title.as_deref(), self.artist.as_deref())
    }

    /// Now Playing for a radio stream (#857): `Artist - Title` with a plain hyphen, the way
    /// players split an ICY title, or the title alone. `None` until the title is known: an
    /// "Unknown track" is no use to a listener.
    pub fn stream_title(&self) -> Option<String> {
        let title = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())?;
        Some(match self.artist.as_deref().map(str::trim) {
            Some(a) if !a.is_empty() => format!("{a} - {title}"),
            _ => title.to_string(),
        })
    }

    /// The data keys an overlay binds to, `dj.*`.
    pub fn keys(np: Option<&NowPlaying>) -> Vec<(&'static str, serde_json::Value)> {
        use serde_json::{Value, json};
        match np {
            Some(n) => vec![
                ("dj.playing", Value::Bool(true)),
                ("dj.deck", json!(n.deck)),
                ("dj.title", json!(n.title.as_deref().unwrap_or(UNKNOWN))),
                ("dj.artist", json!(n.artist.as_deref().unwrap_or(""))),
                ("dj.line", json!(n.line())),
                ("dj.bpm", n.bpm.map_or(Value::Null, |b| json!(b))),
            ],
            None => vec![
                ("dj.playing", Value::Bool(false)),
                ("dj.deck", Value::Null),
                ("dj.title", Value::Null),
                ("dj.artist", Value::Null),
                ("dj.line", Value::Null),
                ("dj.bpm", Value::Null),
            ],
        }
    }
}

fn line(title: Option<&str>, artist: Option<&str>) -> String {
    match (title, artist) {
        (Some(t), Some(a)) => format!("{a} – {t}"),
        (Some(t), None) => t.to_string(),
        (None, Some(a)) => format!("{a} – {UNKNOWN}"),
        (None, None) => UNKNOWN.to_string(),
    }
}

// ---- the tracklist ----------------------------------------------------------------------

/// One line of a set's tracklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Played {
    /// When it became now playing, ms since the Unix epoch.
    pub at_ms: u64,
    pub deck: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The rekordbox id, and the player whose media it was on.
    pub rekordbox_id: u32,
    pub player: u8,
}

impl Played {
    pub fn line(&self) -> String {
        line(self.title.as_deref(), self.artist.as_deref())
    }
}

/// Turns now-playing over time into tracklist lines.
#[derive(Debug, Default)]
pub struct Tracklist {
    /// The track now playing, since when, and whether it's been logged.
    current: Option<(TrackRef, u64, bool)>,
}

impl Tracklist {
    /// Sees what's playing at `now_ms` (call it often; each second is plenty). Returns a line
    /// when the track now playing has just reached `min_play_ms`.
    pub fn observe(
        &mut self,
        np: Option<&NowPlaying>,
        now_ms: u64,
        min_play_ms: u64,
    ) -> Option<Played> {
        let Some(np) = np else {
            self.current = None;
            return None;
        };
        match &mut self.current {
            Some((t, _, _)) if *t == np.track => {}
            _ => self.current = Some((np.track, now_ms, false)),
        }
        let (track, since, logged) = self.current.as_mut()?;
        if *logged || now_ms.saturating_sub(*since) < min_play_ms {
            return None;
        }
        *logged = true;
        Some(Played {
            at_ms: *since,
            deck: np.deck,
            title: np.title.clone(),
            artist: np.artist.clone(),
            rekordbox_id: track.id,
            player: track.player,
        })
    }
}

/// The tracklists on disk: one append-only JSON-lines file per stream, `<dir>/<stream>.jsonl`,
/// like the markers. A torn line is skipped.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, stream: u64) -> PathBuf {
        self.dir.join(format!("{stream}.jsonl"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn add(&self, stream: u64, p: &Played) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(p).map_err(std::io::Error::other)?;
        line.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(stream))?
            .write_all(&line)
    }

    /// A stream's tracklist, oldest first. No file: empty.
    pub fn list(&self, stream: u64) -> std::io::Result<Vec<Played>> {
        let bytes = match std::fs::read(self.path(stream)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_slice(l).ok())
            .collect())
    }
}

// ---- the listener's state ---------------------------------------------------------------

/// A dbserver question the engine should ask, off the async runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookup {
    pub track: TrackRef,
    /// The source player's address, from its keep-alive.
    pub ip: Ipv4Addr,
    /// The player number to ask as ([`dbserver::asking_number`]).
    pub asking: u8,
}

/// What a tick of the listener says to do.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Step {
    /// Ask the dbserver this, then hand the answer to [`Listener::metadata`].
    pub lookup: Option<Lookup>,
    /// What's playing now. Only meaningful when `hold` is false.
    pub now_playing: Option<NowPlaying>,
    /// The track now playing is waiting on its title: keep showing the last one.
    pub hold: bool,
}

/// Something worth logging about a packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// A device first heard from (its first keep-alive).
    Device(packets::KeepAlive),
    /// Another device announces the player number this listener uses.
    Clash(Ipv4Addr),
}

/// The CDJ listener without its sockets: packets in, now playing and dbserver questions out.
#[derive(Debug)]
pub struct Listener {
    ours: u8,
    our_ip: Option<Ipv4Addr>,
    decks: Decks,
    current: Option<u8>,
    cache: HashMap<TrackRef, TrackInfo>,
    pending: std::collections::HashSet<TrackRef>,
}

impl Listener {
    /// Announcing as player `ours` from `our_ip` (its own keep-alives come back to it on the
    /// broadcast and are ignored).
    pub fn new(ours: u8, our_ip: Option<Ipv4Addr>) -> Self {
        Self {
            ours,
            our_ip,
            decks: Decks::default(),
            current: None,
            cache: HashMap::new(),
            pending: Default::default(),
        }
    }

    pub fn set_our_ip(&mut self, ip: Ipv4Addr) {
        self.our_ip = Some(ip);
    }

    pub fn decks(&self) -> &Decks {
        &self.decks
    }

    /// A packet that came in on `port` from `from`.
    pub fn on_packet(&mut self, port: u16, from: Ipv4Addr, b: &[u8], now_ms: u64) -> Option<Heard> {
        match packets::parse(port, b)? {
            packets::Packet::KeepAlive(k) => {
                if Some(from) == self.our_ip || Some(k.ip) == self.our_ip {
                    return None;
                }
                if k.device == self.ours {
                    return Some(Heard::Clash(k.ip));
                }
                let new = self.decks.ip(k.device).is_none();
                self.decks.address(k.device, k.ip, now_ms);
                new.then_some(Heard::Device(k))
            }
            packets::Packet::Status(s) => {
                self.decks.status(s, now_ms);
                None
            }
            packets::Packet::Beat(_) => None,
        }
    }

    /// The dbserver's answer for `track`. A failure is remembered as no title, so it isn't
    /// asked again every second.
    pub fn metadata(&mut self, track: TrackRef, info: Result<TrackInfo, String>) {
        self.pending.remove(&track);
        self.cache.insert(track, info.unwrap_or_default());
    }

    /// Call about once a second.
    pub fn tick(&mut self, now_ms: u64) -> Step {
        self.decks.expire(now_ms);
        self.current = pick(&self.decks, self.current);
        let Some(deck) = self.current.and_then(|d| self.decks.get(d)) else {
            return Step::default();
        };
        let s = deck.status.clone();
        let Some(track) = s.track else {
            return Step::default();
        };
        if !has_metadata(&track) {
            return Step {
                now_playing: Some(NowPlaying::from_status(&s, track, &TrackInfo::default())),
                ..Default::default()
            };
        }
        if let Some(info) = self.cache.get(&track) {
            return Step {
                now_playing: Some(NowPlaying::from_status(&s, track, info)),
                ..Default::default()
            };
        }
        if self.pending.contains(&track) {
            return Step {
                hold: true,
                ..Default::default()
            };
        }
        let seen = self.decks.seen();
        let ask = self.decks.ip(track.player).zip(dbserver::asking_number(
            self.ours,
            track.player,
            &seen,
        ));
        let Some((ip, asking)) = ask else {
            // Nowhere to ask: no keep-alive from the source player yet, or no number to use.
            self.cache.insert(track, TrackInfo::default());
            return Step {
                now_playing: Some(NowPlaying::from_status(&s, track, &TrackInfo::default())),
                ..Default::default()
            };
        };
        self.pending.insert(track);
        Step {
            lookup: Some(Lookup { track, ip, asking }),
            hold: true,
            ..Default::default()
        }
    }
}

// ---- !id --------------------------------------------------------------------------------

/// Why `!id` got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quiet {
    NotACommand,
    Off,
    NotADjStream,
    Cooldown,
}

/// `!id` (or `!track`, `!song`) at the start of a message, any case.
pub fn is_id_command(text: &str) -> bool {
    text.split_whitespace()
        .next()
        .and_then(|w| w.strip_prefix('!'))
        .is_some_and(|w| matches!(w.to_lowercase().as_str(), "id" | "track" | "song"))
}

/// `!id`'s cooldowns. In memory only.
#[derive(Debug, Default)]
pub struct Ids {
    last: HashMap<Platform, u64>,
}

impl Ids {
    /// Answers `!id`. `title` is the stream's title (`None` keeps it quiet), `bench_keyword`
    /// the `[bench]` one.
    pub fn on_chat(
        &mut self,
        config: &DjConfig,
        bench_keyword: &str,
        m: &ChatMessage,
        title: Option<&str>,
        np: Option<&NowPlaying>,
        now_ms: u64,
    ) -> Result<Reply, Quiet> {
        if m.kind == Kind::System || !is_id_command(&message_text(m)) {
            return Err(Quiet::NotACommand);
        }
        if !config.enabled {
            return Err(Quiet::Off);
        }
        if !config.runs_for(title, bench_keyword) {
            return Err(Quiet::NotADjStream);
        }
        let moderator = m
            .user
            .roles
            .iter()
            .any(|r| r == "broadcaster" || r == "moderator");
        if !moderator
            && let Some(last) = self.last.get(&m.platform)
            && now_ms < last + config.cooldown_secs * 1000
        {
            return Err(Quiet::Cooldown);
        }
        self.last.insert(m.platform, now_ms);
        let who = format!("@{}", m.user.display.trim_start_matches('@'));
        let text = match np {
            Some(n) => match n.bpm {
                Some(b) => format!("{who} now playing: {} ({b} BPM)", n.line()),
                None => format!("{who} now playing: {}", n.line()),
            },
            None => format!("{who} nothing's playing on the decks right now."),
        };
        Ok(Reply {
            platform: m.platform,
            text,
        })
    }
}

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;

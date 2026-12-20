// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream markers (#687): "something happened here" while live, for clips and VOD chapters
//! (#688) after the stream.
//!
//! No network code here. The API drops a marker from a deck key, the booth or `!clip` in chat
//! and hands it to a [`Store`]; the engine also asks Twitch for a stream marker of its own and
//! records what Twitch said ([`TwitchResult`]).
//!
//! Rules:
//! - **A marker belongs to one stream**, the stream events session (`stream_events::Session`)
//!   open when it was dropped. Its `stream` is that session's id, which is also its go-live
//!   time, so `offset_ms` is stream time: how far into the stream it was dropped. Off air
//!   there's no stream, and no marker.
//! - **One append-only JSON-lines file per stream**, `<dir>/<stream>.jsonl`, the same shape as
//!   the stream events log. A line torn by a crash is skipped, not fatal. Twitch's answer comes
//!   after the marker is saved, so it's a line of its own that names the marker.
//! - **`!clip [note]` counts from the broadcaster, moderators and VIPs only** ([`may_mark`]),
//!   and at most once per cooldown ([`MarkersConfig::cooldown_ms`]) across every chatter: five
//!   mods typing `!clip` at the same moment make one marker. Deck and booth presses never wait
//!   on the cooldown, since the person at the desk meant it.
//! - **A note is at most [`MAX_NOTE`] characters**, Twitch's limit for a marker's
//!   description. The API refuses a longer one; chat's is cut to fit.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::chat::Platform;

/// The chat command.
pub const COMMAND: &str = "!clip";

/// The longest note, in characters: Twitch's limit for a stream marker's description.
pub const MAX_NOTE: usize = 140;

/// The longest name a marker keeps for who made it.
pub const MAX_BY: usize = 100;

/// Seconds between two markers from chat, unless `[markers] cooldown_s` says otherwise.
pub const DEFAULT_COOLDOWN_S: u64 = 30;

/// Chat roles that may drop a marker.
pub const ROLES: &[&str] = &["broadcaster", "moderator", "vip"];

/// `[markers]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkersConfig {
    /// Whether `!clip` in chat drops a marker. Default on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<bool>,
    /// Seconds between two markers from chat, across every chatter (default
    /// [`DEFAULT_COOLDOWN_S`]). `0` turns the cooldown off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_s: Option<u64>,
}

impl MarkersConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn chat_enabled(&self) -> bool {
        self.chat.unwrap_or(true)
    }

    pub fn cooldown_ms(&self) -> u64 {
        self.cooldown_s.unwrap_or(DEFAULT_COOLDOWN_S) * 1000
    }
}

/// Where a marker came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The API: the booth, a script.
    Api,
    /// A Stream Deck key.
    Deck,
    /// `!clip` in chat.
    Chat,
}

/// What came of asking Twitch for a stream marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TwitchState {
    /// Twitch made one; `id` is its marker id.
    Created,
    /// The sign-in lacks `channel:manage:broadcast`.
    MissingScope,
    /// Twitch says the channel isn't live (or keeps no VODs).
    NotLive,
    NotSignedIn,
    /// Platforms are off on this engine.
    Off,
    /// Anything else; `message` says what.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwitchResult {
    pub state: TwitchState,
    /// Twitch's marker id, when it made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Where it landed in Twitch's VOD, in seconds, as Twitch counts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_s: Option<u64>,
    /// Why not, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl TwitchResult {
    pub fn created(id: impl Into<String>, position_s: Option<u64>) -> Self {
        Self {
            state: TwitchState::Created,
            id: Some(id.into()),
            position_s,
            message: None,
        }
    }

    pub fn not(state: TwitchState, message: impl Into<String>) -> Self {
        Self {
            state,
            id: None,
            position_s: None,
            message: Some(message.into()),
        }
    }
}

/// One marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// 1, 2, 3… within its stream.
    pub id: u64,
    /// The stream it belongs to: the stream events session id, which is its go-live time.
    pub stream: u64,
    /// Stream time: milliseconds since go-live.
    pub offset_ms: u64,
    /// Wall time: milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// Who made it: the chatter's display name, the token's id, or `deck`/`api`.
    pub by: String,
    pub source: Source,
    /// The chat it came from, for a `!clip`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Twitch's stream marker, once Twitch answered. Absent: not asked (yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twitch: Option<TwitchResult>,
}

/// A marker to drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMarker {
    pub by: String,
    pub source: Source,
    pub platform: Option<Platform>,
    pub note: Option<String>,
}

/// Checks a note from the API: trimmed, empty is none, over [`MAX_NOTE`] characters is an
/// error.
pub fn note(raw: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(n) = raw.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if n.chars().count() > MAX_NOTE {
        return Err(format!("a marker's note is at most {MAX_NOTE} characters"));
    }
    Ok(Some(n.to_string()))
}

/// `!clip` or `!clip <note>` (any case), with the note trimmed and cut to [`MAX_NOTE`]
/// characters. `None` when `text` isn't the command (`!clipboard` isn't).
pub fn chat_command(text: &str) -> Option<Option<String>> {
    let t = text.trim();
    let head = t.get(..COMMAND.len())?;
    if !head.eq_ignore_ascii_case(COMMAND) {
        return None;
    }
    let rest = &t[COMMAND.len()..];
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let n = rest.trim();
    Some((!n.is_empty()).then(|| n.chars().take(MAX_NOTE).collect()))
}

/// Whether a chatter with `roles` may drop a marker: the broadcaster, a moderator, a VIP.
pub fn may_mark(roles: &[String]) -> bool {
    roles.iter().any(|r| ROLES.contains(&r.as_str()))
}

#[derive(Debug, thiserror::Error)]
pub enum MarkerError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

type Result<T> = std::result::Result<T, MarkerError>;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> MarkerError + '_ {
    move |source| MarkerError::Io {
        path: path.to_owned(),
        source,
    }
}

/// One line of a stream's file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    Marker(Box<Marker>),
    /// Twitch's answer for marker `id`.
    Twitch {
        id: u64,
        twitch: TwitchResult,
    },
}

struct OpenStream {
    stream: u64,
    markers: Vec<Marker>,
    file: File,
    path: PathBuf,
}

/// Every stream's markers, on disk, with the latest stream's in memory.
pub struct Store {
    dir: PathBuf,
    current: Option<OpenStream>,
    /// When the last marker from chat was dropped (wall time, ms). Memory only.
    last_chat_ms: Option<u64>,
}

impl Store {
    /// Opens (creating if needed) the store in `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(io(&dir))?;
        Ok(Self {
            dir,
            current: None,
            last_chat_ms: None,
        })
    }

    fn path(&self, stream: u64) -> PathBuf {
        self.dir.join(format!("{stream}.jsonl"))
    }

    /// The streams with markers, oldest first.
    pub fn streams(&self) -> Vec<u64> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let set: BTreeSet<u64> = entries
            .filter_map(|entry| {
                let name = entry.ok()?.file_name();
                name.to_str()?.strip_suffix(".jsonl")?.parse().ok()
            })
            .collect();
        set.into_iter().collect()
    }

    /// Stream `stream`'s markers, oldest first. A stream with none is empty.
    pub fn list(&self, stream: u64) -> Result<Vec<Marker>> {
        if let Some(c) = self.current.as_ref().filter(|c| c.stream == stream) {
            return Ok(c.markers.clone());
        }
        let path = self.path(stream);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(replay(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(io(&path)(e)),
        }
    }

    /// Makes `stream` the one in memory, reading what it already has (an engine restarted
    /// mid-stream carries on numbering).
    fn select(&mut self, stream: u64) -> Result<&mut OpenStream> {
        if self.current.as_ref().is_none_or(|c| c.stream != stream) {
            let path = self.path(stream);
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(io(&path)(e)),
            };
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(io(&path))?;
            // A torn last line stays on a line of its own, so it's the only one lost.
            if bytes.last().is_some_and(|&b| b != b'\n') {
                file.write_all(b"\n").map_err(io(&path))?;
            }
            self.current = Some(OpenStream {
                stream,
                markers: replay(&bytes),
                file,
                path,
            });
        }
        Ok(self.current.as_mut().expect("just selected"))
    }

    /// Drops a marker on `stream` (the open session's id, its go-live time) at `now_ms`.
    pub fn add(&mut self, stream: u64, m: NewMarker, now_ms: u64) -> Result<Marker> {
        let open = self.select(stream)?;
        let marker = Marker {
            id: open.markers.last().map_or(1, |l| l.id + 1),
            stream,
            offset_ms: now_ms.saturating_sub(stream),
            at_ms: now_ms,
            by: m.by.chars().take(MAX_BY).collect(),
            source: m.source,
            platform: m.platform,
            note: m.note,
            twitch: None,
        };
        append(
            &mut open.file,
            &open.path,
            &Line::Marker(Box::new(marker.clone())),
        )?;
        open.markers.push(marker.clone());
        Ok(marker)
    }

    /// Records Twitch's answer for marker `id` of `stream`. Returns the marker as it is now,
    /// `None` when there's no such marker.
    pub fn set_twitch(
        &mut self,
        stream: u64,
        id: u64,
        twitch: TwitchResult,
    ) -> Result<Option<Marker>> {
        let open = self.select(stream)?;
        let Some(at) = open.markers.iter().position(|m| m.id == id) else {
            return Ok(None);
        };
        append(
            &mut open.file,
            &open.path,
            &Line::Twitch {
                id,
                twitch: twitch.clone(),
            },
        )?;
        open.markers[at].twitch = Some(twitch);
        Ok(Some(open.markers[at].clone()))
    }

    /// Whether a `!clip` at `now_ms` is past the cooldown; if so, the cooldown starts again.
    pub fn take_chat_turn(&mut self, now_ms: u64, cooldown_ms: u64) -> bool {
        if self
            .last_chat_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < cooldown_ms && now_ms >= last)
        {
            return false;
        }
        self.last_chat_ms = Some(now_ms);
        true
    }
}

fn replay(bytes: &[u8]) -> Vec<Marker> {
    let mut markers: Vec<Marker> = Vec::new();
    for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<Line>(raw) {
            Ok(Line::Marker(m)) => markers.push(*m),
            Ok(Line::Twitch { id, twitch }) => {
                if let Some(m) = markers.iter_mut().find(|m| m.id == id) {
                    m.twitch = Some(twitch);
                }
            }
            Err(_) => {}
        }
    }
    markers
}

fn append(file: &mut File, path: &Path, line: &Line) -> Result<()> {
    let mut buf = serde_json::to_vec(line).expect("a marker line always serializes");
    buf.push(b'\n');
    file.write_all(&buf).map_err(io(path))?;
    file.sync_data().map_err(io(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "cw-markers-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn deck(note: Option<&str>) -> NewMarker {
        NewMarker {
            by: "deck".into(),
            source: Source::Deck,
            platform: None,
            note: note.map(str::to_string),
        }
    }

    fn mod_clip(name: &str, note: &str) -> NewMarker {
        NewMarker {
            by: name.into(),
            source: Source::Chat,
            platform: Some(Platform::Twitch),
            note: Some(note.into()),
        }
    }

    /// Go-live at 1_700_000_000_000 ms.
    const LIVE: u64 = 1_700_000_000_000;

    #[test]
    fn a_marker_keeps_stream_time_from_go_live_and_wall_time() {
        let d = Dir::new("offsets");
        let mut s = Store::open(&d.0).unwrap();
        let a = s.add(LIVE, deck(None), LIVE + 90_500).unwrap();
        let b = s
            .add(LIVE, mod_clip("Mod", "the cap popped"), LIVE + 3_723_000)
            .unwrap();
        assert_eq!((a.id, a.offset_ms, a.at_ms), (1, 90_500, LIVE + 90_500));
        assert_eq!(
            (b.id, b.offset_ms),
            (2, 3_723_000),
            "1:02:03 into the stream"
        );
        assert_eq!(b.stream, LIVE);
        // A clock that steps back before go-live is stream time zero, not a wrap.
        let c = s.add(LIVE, deck(None), LIVE - 5).unwrap();
        assert_eq!(c.offset_ms, 0);
    }

    #[test]
    fn markers_survive_a_restart_with_twitch_answers_and_a_torn_line() {
        let d = Dir::new("roundtrip");
        {
            let mut s = Store::open(&d.0).unwrap();
            s.add(LIVE, deck(Some("first smoke")), LIVE + 1_000)
                .unwrap();
            s.add(LIVE, mod_clip("ModPerson", "fixed it"), LIVE + 2_000)
                .unwrap();
            let m = s
                .set_twitch(LIVE, 2, TwitchResult::created("tw-1", Some(2)))
                .unwrap()
                .unwrap();
            assert_eq!(m.twitch.unwrap().id.as_deref(), Some("tw-1"));
            assert!(
                s.set_twitch(LIVE, 9, TwitchResult::created("x", None))
                    .unwrap()
                    .is_none()
            );
        }
        // A crash mid-write leaves half a line.
        let path = d.0.join(format!("{LIVE}.jsonl"));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"t":"marker","id":3,"str"#).unwrap();
        drop(f);

        let mut s = Store::open(&d.0).unwrap();
        let got = s.list(LIVE).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].note.as_deref(), Some("first smoke"));
        assert_eq!(got[0].source, Source::Deck);
        assert_eq!(got[1].by, "ModPerson");
        assert_eq!(got[1].platform, Some(Platform::Twitch));
        assert_eq!(got[1].twitch.as_ref().unwrap().state, TwitchState::Created);
        // Numbering carries on after the restart, past the torn line.
        let next = s.add(LIVE, deck(None), LIVE + 3_000).unwrap();
        assert_eq!(next.id, 3);
        assert_eq!(Store::open(&d.0).unwrap().list(LIVE).unwrap().len(), 3);
    }

    #[test]
    fn each_stream_has_its_own_markers() {
        let d = Dir::new("streams");
        let mut s = Store::open(&d.0).unwrap();
        let later = LIVE + 86_400_000;
        s.add(LIVE, deck(None), LIVE + 10).unwrap();
        s.add(later, deck(None), later + 20).unwrap();
        s.add(later, deck(None), later + 30).unwrap();
        assert_eq!(s.streams(), vec![LIVE, later]);
        assert_eq!(s.list(LIVE).unwrap().len(), 1, "read back from disk");
        assert_eq!(s.list(later).unwrap().len(), 2);
        assert_eq!(s.list(later).unwrap()[1].id, 2);
        assert!(s.list(42).unwrap().is_empty());
    }

    #[test]
    fn the_file_is_json_lines_a_recap_can_read() {
        let d = Dir::new("shape");
        let mut s = Store::open(&d.0).unwrap();
        s.add(LIVE, mod_clip("M", "drop"), LIVE + 5_000).unwrap();
        s.set_twitch(
            LIVE,
            1,
            TwitchResult::not(TwitchState::MissingScope, "sign in again"),
        )
        .unwrap();
        let text = std::fs::read_to_string(d.0.join(format!("{LIVE}.jsonl"))).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["t"], "marker");
        assert_eq!(lines[0]["offset_ms"], 5_000);
        assert_eq!(lines[0]["source"], "chat");
        assert_eq!(lines[0]["platform"], "twitch");
        assert!(lines[0].get("twitch").is_none());
        assert_eq!(lines[1]["t"], "twitch");
        assert_eq!(lines[1]["twitch"]["state"], "missing_scope");
    }

    #[test]
    fn the_chat_cooldown_is_shared_and_configurable() {
        let d = Dir::new("cooldown");
        let mut s = Store::open(&d.0).unwrap();
        let cfg = MarkersConfig::default();
        assert_eq!(cfg.cooldown_ms(), 30_000);
        assert!(s.take_chat_turn(1_000, cfg.cooldown_ms()));
        assert!(!s.take_chat_turn(1_001, cfg.cooldown_ms()), "a second mod");
        assert!(!s.take_chat_turn(30_999, cfg.cooldown_ms()));
        assert!(s.take_chat_turn(31_000, cfg.cooldown_ms()));
        // Off.
        let off = MarkersConfig {
            cooldown_s: Some(0),
            ..Default::default()
        };
        assert!(s.take_chat_turn(31_000, off.cooldown_ms()));
        assert!(s.take_chat_turn(31_000, off.cooldown_ms()));
        // A clock that steps back doesn't lock chat out.
        assert!(s.take_chat_turn(10, cfg.cooldown_ms()));
    }

    #[test]
    fn the_command_takes_an_optional_note() {
        assert_eq!(chat_command("!clip"), Some(None));
        assert_eq!(chat_command("  !CLIP  "), Some(None));
        assert_eq!(
            chat_command("!clip  that board just died "),
            Some(Some("that board just died".into()))
        );
        assert_eq!(chat_command("!clipboard"), None);
        assert_eq!(chat_command("clip"), None);
        assert_eq!(chat_command("nice !clip"), None);
        assert_eq!(chat_command("!cl"), None);
        assert_eq!(chat_command("!clé"), None);
        assert_eq!(chat_command("!cli\u{e9}"), None, "cut mid-character");
        let long = format!("!clip {}", "é".repeat(200));
        assert_eq!(
            chat_command(&long).unwrap().unwrap().chars().count(),
            MAX_NOTE
        );
    }

    #[test]
    fn only_mods_vips_and_the_broadcaster_may_mark() {
        let r = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(may_mark(&r(&["moderator"])));
        assert!(may_mark(&r(&["subscriber", "vip"])));
        assert!(may_mark(&r(&["broadcaster"])));
        assert!(!may_mark(&r(&[])));
        assert!(!may_mark(&r(&["subscriber", "member", "verified"])));
    }

    #[test]
    fn api_notes_are_checked_not_cut() {
        assert_eq!(note(None).unwrap(), None);
        assert_eq!(note(Some("  ")).unwrap(), None);
        assert_eq!(note(Some(" hi ")).unwrap().as_deref(), Some("hi"));
        assert!(note(Some(&"x".repeat(MAX_NOTE))).is_ok());
        assert!(note(Some(&"x".repeat(MAX_NOTE + 1))).is_err());
    }

    #[test]
    fn config_reads_from_toml() {
        let c: MarkersConfig = toml::from_str("chat = false\ncooldown_s = 10").unwrap();
        assert!(!c.chat_enabled());
        assert_eq!(c.cooldown_ms(), 10_000);
        assert!(MarkersConfig::default().chat_enabled());
        assert!(MarkersConfig::default().is_empty());
    }
}

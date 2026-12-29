// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bench streams (#686): the repair job on the bench, and the meter commands chat can ask.
//!
//! No network code here. The API builds the job card from the data channel, feeds chat lines
//! to [`Meters::on_chat`] with the stream's title and the channel's values, and sends the
//! replies it returns through the chat plugin.
//!
//! **The job lives on the data channel.** benchhud's job feed (`/events/job`, see the engine's
//! `data_feed`) already sets `job.id`, `job.device`, `job.board_id`, `job.status` and
//! `job.external_ref`. This adds one key, `job.fault`: the bench's own one-line fault ("no
//! power", "boot loop after a drop"). It is **not** the customer's `symptoms`, which never go
//! on air: a fault is written by whoever's at the bench, for viewers. benchhud doesn't send
//! one yet, so it's set over the API (`POST /data {"key": "job.fault", "value": "…"}`); the
//! feed takes a `fault` field if benchhud starts sending it, and clears `job.fault` when the
//! selected job changes.
//!
//! **The status is one of four on air**: `diagnosing`, `waiting_on_parts`, `fixed`, `dead`.
//! benchhud's statuses (`open`, `in_progress`, `waiting`, `done`, `scrapped`) and
//! benchhud-intake's (`intake`, `diagnosing`, `quoted`, `awaiting_parts`, `repairing`,
//! `ready`, `closed`, with outcomes `repaired`, `unrepairable`…) map onto them
//! ([`JobStatus::from_raw`]); a status nothing maps keeps its raw text and no phase.
//!
//! **Meter commands** — `!volts`, `!amps`, `!temp` — answer with live readings, and only:
//! - readings the on-air whitelist ([`crate::data::Whitelist`]) allows;
//! - on a stream whose title has the keyword (`BENCH` by default) as a whole word;
//! - once per cooldown per command per platform (moderators and the broadcaster skip it).
//!
//! Readings come from `psu.*` and `dmm.*` (benchhud's meter feed) and `thermal.*`. benchhud
//! has no thermal feed, so `thermal.<name>` is the documented shape for one: any writer with
//! the API token sets `thermal.board` to `"41.2 °C"` (a string as it should read) or `41.2`
//! (a number, read as °C). A DMM reading counts for the command its unit belongs to (`V` for
//! `!volts`, `A` for `!amps`, `°C` for `!temp`). While benchhud's meter feed is down
//! (`benchhud.meter` is `false`), its last values are stale and aren't given.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::{ChatMessage, Kind, Part, Platform};
use crate::data::{Whitelist, matches};

/// `[bench]` in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BenchConfig {
    /// Whether `!volts`, `!amps` and `!temp` answer at all.
    pub meters: bool,
    /// The word a stream's title must have for the meter commands to answer, as a whole word,
    /// case and all. Empty: any title.
    pub title_keyword: String,
    /// Seconds between answers to the same command on the same platform.
    pub cooldown_secs: u64,
    /// Which keys each command reads: exact keys or `prefix.*`. Still only on-air keys.
    pub keys: MeterKeys,
    /// "Will it live?" ([`crate::predictions`]).
    pub prediction: crate::predictions::PredictionConfig,
}

/// The keys each meter command reads, in the order the reply gives them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeterKeys {
    pub volts: Vec<String>,
    pub amps: Vec<String>,
    pub temp: Vec<String>,
}

impl Default for MeterKeys {
    fn default() -> Self {
        let v = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect();
        Self {
            volts: v(&["psu.voltage", "dmm.value"]),
            amps: v(&["psu.current", "dmm.value"]),
            temp: v(&["thermal.*", "dmm.value"]),
        }
    }
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            meters: true,
            title_keyword: "BENCH".into(),
            cooldown_secs: 30,
            keys: MeterKeys::default(),
            prediction: Default::default(),
        }
    }
}

impl BenchConfig {
    /// From the config's top-level tables. A bad `[bench]` is a problem and leaves the defaults.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let Some(v) = extra.get("bench") else {
            return (Self::default(), Vec::new());
        };
        match v.clone().try_into::<BenchConfig>() {
            Ok(c) => match c.check() {
                Ok(()) => (c, Vec::new()),
                Err(e) => (
                    Self::default(),
                    vec![format!("[bench] {e}; using the defaults")],
                ),
            },
            Err(e) => (
                Self::default(),
                vec![format!("[bench] {}; using the defaults", e.message())],
            ),
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.cooldown_secs > 3600 {
            return Err("`cooldown_secs` is at most 3600".into());
        }
        if self.title_keyword.chars().count() > 30 {
            return Err("`title_keyword` is at most 30 characters".into());
        }
        self.prediction.check()
    }

    fn keys(&self, c: MeterCommand) -> &[String] {
        match c {
            MeterCommand::Volts => &self.keys.volts,
            MeterCommand::Amps => &self.keys.amps,
            MeterCommand::Temp => &self.keys.temp,
        }
    }
}

// ---- the job ----------------------------------------------------------------------------

/// Where the job on the bench is, on air.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Diagnosing,
    WaitingOnParts,
    Fixed,
    Dead,
}

impl JobStatus {
    pub const ALL: [JobStatus; 4] = [
        JobStatus::Diagnosing,
        JobStatus::WaitingOnParts,
        JobStatus::Fixed,
        JobStatus::Dead,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Diagnosing => "diagnosing",
            JobStatus::WaitingOnParts => "waiting_on_parts",
            JobStatus::Fixed => "fixed",
            JobStatus::Dead => "dead",
        }
    }

    /// How it reads on screen.
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Diagnosing => "Diagnosing",
            JobStatus::WaitingOnParts => "Waiting on parts",
            JobStatus::Fixed => "Fixed",
            JobStatus::Dead => "Dead",
        }
    }

    /// One of the four from benchhud's, benchhud-intake's or our own words. Case, spaces,
    /// `-` and `_` don't matter. `None` for a status that doesn't say (`quoted`, `closed`
    /// without an outcome, anything new).
    pub fn from_raw(raw: &str) -> Option<Self> {
        let k: String = raw
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '-' { '_' } else { c })
            .collect();
        Some(match k.as_str() {
            // benchhud: open, in_progress. intake: awaiting_arrival, intake, diagnosing,
            // repairing. Anything on the bench and not stuck is being worked out.
            "diagnosing" | "open" | "in_progress" | "intake" | "repairing" | "awaiting_arrival" => {
                JobStatus::Diagnosing
            }
            "waiting_on_parts" | "waiting" | "awaiting_parts" | "on_hold" => {
                JobStatus::WaitingOnParts
            }
            "fixed" | "done" | "ready" | "repaired" => JobStatus::Fixed,
            "dead" | "scrapped" | "unrepairable" => JobStatus::Dead,
            _ => return None,
        })
    }
}

/// The job card: what's on the bench, from on-air keys only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    /// benchhud's job id, when it sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    /// The bench's one-line fault (`job.fault`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    /// One of the four, when the raw status maps onto one.
    pub status: Option<JobStatus>,
    /// The status as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_raw: Option<String>,
    /// How `status` reads on screen; the raw text when it maps onto none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
}

/// A data value as text: strings trimmed, numbers as written, nothing for null or blank.
fn text(v: Option<Value>) -> Option<String> {
    let s = match v? {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

impl Job {
    /// The job from on-air values (`on_air(key)` gives a key's value only when it may go on
    /// air). `None` when there's no device: nothing is selected (benchhud's feed clears every
    /// `job.*` key then), or `job.device` isn't on air.
    pub fn from_on_air(on_air: impl Fn(&str) -> Option<Value>) -> Option<Job> {
        let device = text(on_air("job.device"))?;
        let status_raw = text(on_air("job.status"));
        let status = status_raw.as_deref().and_then(JobStatus::from_raw);
        Some(Job {
            id: text(on_air("job.id")),
            device,
            board_id: text(on_air("job.board_id")),
            fault: text(on_air("job.fault")),
            status,
            status_label: status
                .map(|s| s.label().to_string())
                .or_else(|| status_raw.clone()),
            status_raw,
        })
    }
}

// ---- the title gate ---------------------------------------------------------------------

/// Whether `title` has `keyword` as a whole word, case and all: `BENCH: iPhone 12` and
/// `Live at the BENCH` do, `BENCHMARK night` and `bench day` don't. An empty keyword lets
/// any title through.
pub fn title_allows(keyword: &str, title: &str) -> bool {
    if keyword.is_empty() {
        return true;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    title.match_indices(keyword).any(|(at, _)| {
        let before = title[..at].chars().next_back();
        let after = title[at + keyword.len()..].chars().next();
        !before.is_some_and(word) && !after.is_some_and(word)
    })
}

// ---- meter commands ---------------------------------------------------------------------

/// A meter command in chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeterCommand {
    Volts,
    Amps,
    Temp,
}

impl MeterCommand {
    /// `!volts`, `!amps` or `!temp` at the start of `text`, any case; anything after is
    /// ignored.
    pub fn parse(text: &str) -> Option<Self> {
        let first = text.split_whitespace().next()?.strip_prefix('!')?;
        Some(match first.to_lowercase().as_str() {
            "volts" | "voltage" => MeterCommand::Volts,
            "amps" | "current" => MeterCommand::Amps,
            "temp" | "temps" => MeterCommand::Temp,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MeterCommand::Volts => "volts",
            MeterCommand::Amps => "amps",
            MeterCommand::Temp => "temp",
        }
    }

    /// Whether a DMM unit is this command's: `V`, `mV`, `VDC`, `DCV`… for volts; `A`, `mA`…
    /// for amps; `°C`, `°F` for temp.
    fn dmm_unit(self, unit: &str) -> bool {
        let u = unit
            .to_lowercase()
            .replace("dc", "")
            .replace("ac", "")
            .replace("deg", "")
            .replace('°', "");
        let kind = match u.trim() {
            "v" | "mv" | "kv" | "uv" | "µv" => MeterCommand::Volts,
            "a" | "ma" | "ua" | "µa" => MeterCommand::Amps,
            "c" | "f" => MeterCommand::Temp,
            _ => return false,
        };
        kind == self
    }
}

/// How a key reads in a reply: `psu.voltage` is `PSU`, `thermal.board` is `board`.
fn label(key: &str) -> String {
    match key.split_once('.') {
        Some(("psu", _)) => "PSU".into(),
        Some(("dmm", _)) => "DMM".into(),
        Some(("thermal", rest)) => rest.replace(['_', '.'], " "),
        _ => key.into(),
    }
}

/// The unit a PSU key is in: benchhud sends the bare number (`0.00`).
fn psu_unit(key: &str) -> Option<&'static str> {
    match key {
        "psu.voltage" => Some("V"),
        "psu.current" | "psu.max_current" => Some("A"),
        "psu.power" => Some("W"),
        _ => None,
    }
}

/// A reading with its unit on the end, as the number and the unit: `+0.0007V` is `+0.0007`
/// and `V`. `None` when it doesn't start with a number (`OL`, `ERR`) or has nothing after it.
fn split_unit(reading: &str) -> Option<(&str, &str)> {
    let end = reading.find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.')))?;
    let (number, unit) = (&reading[..end], reading[end..].trim());
    (number.parse::<f64>().is_ok() && !unit.is_empty()).then_some((number, unit))
}

/// The on-air readings `cmd` gives from `values` (every key the channel has, on air or not):
/// `(label, reading)` in the configured order. Only keys `whitelist` allows; never a value
/// that's null or blank; nothing from benchhud's meter while its feed is down.
pub fn readings(
    cmd: MeterCommand,
    keys: &[String],
    whitelist: &Whitelist,
    values: &BTreeMap<String, Value>,
) -> Vec<(String, String)> {
    let meter_down = values.get("benchhud.meter") == Some(&Value::Bool(false));
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for pattern in keys {
        for (key, v) in values.iter().filter(|(k, _)| matches(pattern, k)) {
            if seen.contains(key) || !whitelist.allows(key) {
                continue;
            }
            if meter_down && (key.starts_with("psu.") || key.starts_with("dmm.")) {
                continue;
            }
            seen.push(key.clone());
            let reading = if key == "dmm.value" {
                // A DMM reading only counts for its unit's command, and carries the unit. It's
                // in `dmm.unit`, or on the end of the value with that blank.
                let (Some(value), Some(unit)) = (
                    text(Some(v.clone())),
                    values
                        .get("dmm.unit")
                        .filter(|_| whitelist.allows("dmm.unit")),
                ) else {
                    continue;
                };
                let (number, unit) = match text(Some(unit.clone())) {
                    Some(unit) => (value, unit),
                    None => match split_unit(&value) {
                        Some((n, u)) => (n.to_owned(), u.to_owned()),
                        None => continue,
                    },
                };
                if !cmd.dmm_unit(&unit) {
                    continue;
                }
                format!("{number} {unit}")
            } else if key.starts_with("thermal.") && v.is_number() {
                format!("{} °C", text(Some(v.clone())).unwrap_or_default())
            } else {
                match (text(Some(v.clone())), psu_unit(key)) {
                    (Some(r), Some(unit)) if r.parse::<f64>().is_ok() => format!("{r} {unit}"),
                    (Some(r), _) => r,
                    (None, _) => continue,
                }
            };
            out.push((label(key), reading));
        }
    }
    out
}

/// A chat reply: send `text` to `platform`'s chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reply {
    pub platform: Platform,
    pub text: String,
}

/// Why a meter command got no reply; for the log and the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quiet {
    /// Not a meter command.
    NotACommand,
    /// `[bench] meters = false`.
    Off,
    /// The stream's title doesn't have the keyword (or there's no title to check).
    NotABenchStream,
    /// Answered this command on this platform too recently.
    Cooldown,
}

/// The meter commands' cooldowns. In memory only.
#[derive(Debug, Default)]
pub struct Meters {
    last: HashMap<(MeterCommand, Platform), u64>,
}

/// The text a chat message carries, emotes left out.
pub fn message_text(m: &ChatMessage) -> String {
    m.parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } => Some(text.as_str()),
            Part::Emote { .. } => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl Meters {
    /// Answers a meter command. `title` is the stream's title on the message's platform
    /// (`None` when it can't be read, which keeps the commands quiet); `values` is every key
    /// the data channel has.
    pub fn on_chat(
        &mut self,
        config: &BenchConfig,
        m: &ChatMessage,
        title: Option<&str>,
        whitelist: &Whitelist,
        values: &BTreeMap<String, Value>,
        now_ms: u64,
    ) -> Result<Reply, Quiet> {
        if m.kind == Kind::System {
            return Err(Quiet::NotACommand);
        }
        let cmd = MeterCommand::parse(&message_text(m)).ok_or(Quiet::NotACommand)?;
        if !config.meters {
            return Err(Quiet::Off);
        }
        if !title.is_some_and(|t| title_allows(&config.title_keyword, t)) {
            return Err(Quiet::NotABenchStream);
        }
        let roles = &m.user.roles;
        let moderator = roles.iter().any(|r| r == "broadcaster" || r == "moderator");
        let slot = (cmd, m.platform);
        if !moderator
            && let Some(last) = self.last.get(&slot)
            && now_ms < last + config.cooldown_secs * 1000
        {
            return Err(Quiet::Cooldown);
        }
        self.last.insert(slot, now_ms);
        let got = readings(cmd, config.keys(cmd), whitelist, values);
        let who = format!("@{}", m.user.display.trim_start_matches('@'));
        let text = if got.is_empty() {
            format!("{who} no live {} reading right now.", cmd.as_str())
        } else {
            let parts: Vec<String> = got.into_iter().map(|(l, r)| format!("{l} {r}")).collect();
            format!("{who} {}", parts.join(" · "))
        };
        Ok(Reply {
            platform: m.platform,
            text,
        })
    }
}

#[cfg(test)]
mod tests;

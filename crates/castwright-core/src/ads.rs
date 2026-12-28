// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch ad breaks (#870): the break running now, the next one Twitch has scheduled, snoozes,
//! and an optional break scene. The engine reads Twitch; this is the part that decides.
//!
//! - **A break** comes from EventSub's `channel.ad_break.begin` ([`AdBreak::from_event`]). It
//!   ends at `started_at + duration_seconds`; nothing tells the engine it ended, so
//!   [`Ads::tick`] ends it on the clock.
//! - **The schedule** is Get Ad Schedule ([`AdSchedule::from_helix`]). It's read on going live,
//!   right after each break ends, right after a snooze, and every [`SCHEDULE_EVERY_MS`] while
//!   live. Never off air: off air the schedule is cleared, not kept stale.
//! - **The break scene** (`[ads] break_scene`, off by default): a break switches program to it
//!   and its end switches back to the scene that was on, unless the streamer moved program
//!   during the break. Only while live.
//!
//! Times are ms since the Unix epoch, and every call takes `now`, so tests run on a clock of
//! their own.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::Id;

/// How often the schedule is read while live, when nothing else asked for it sooner.
pub const SCHEDULE_EVERY_MS: u64 = 5 * 60 * 1000;
/// How soon a failed schedule read is tried again.
pub const RETRY_MS: u64 = 60 * 1000;
/// A break's `started_at` further than this from the engine's clock is taken as "now": a
/// skewed clock shouldn't make a 90-second break look over, or ten minutes long.
pub const MAX_SKEW_MS: u64 = 60 * 1000;

/// `[ads]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdsConfig {
    /// A scene to put on program while an ad break runs, and switch back from when it ends.
    /// Absent: program is left alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub break_scene: Option<String>,
}

impl AdsConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What's wrong with it, against the config's scene ids.
    pub fn problems(&self, scenes: &[&Id]) -> Vec<String> {
        match self.break_scene.as_deref() {
            None => Vec::new(),
            Some("") => vec!["`[ads] break_scene` is empty: name a scene, or leave it out".into()],
            Some(s) if !scenes.iter().any(|id| id.as_str() == s) => {
                vec![format!("`[ads] break_scene` names unknown scene `{s}`")]
            }
            Some(_) => Vec::new(),
        }
    }
}

/// A break that started, from `channel.ad_break.begin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdBreak {
    /// Twitch's `started_at`; `None` when it didn't parse (the break is taken to start now).
    pub started_at_ms: Option<u64>,
    pub duration_s: u32,
    /// Ads Manager ran it, not the streamer or an editor.
    pub automatic: bool,
}

impl AdBreak {
    /// A `channel.ad_break.begin` event's fields. `None` without a length.
    pub fn from_event(e: &Value) -> Option<Self> {
        let duration_s = uint(&e["duration_seconds"]).filter(|d| *d > 0)?;
        Some(Self {
            started_at_ms: e["started_at"]
                .as_str()
                .and_then(crate::stream_events::parse_rfc3339)
                .and_then(|s| u64::try_from(s).ok())
                .map(|s| s * 1000),
            duration_s: u32::try_from(duration_s).unwrap_or(u32::MAX),
            automatic: e["is_automatic"].as_bool().unwrap_or(false),
        })
    }
}

/// Get Ad Schedule's answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AdSchedule {
    /// `None` when Twitch has nothing scheduled (it says 0).
    pub next_at_ms: Option<u64>,
    pub next_length_s: Option<u32>,
    pub snoozes_left: u32,
    /// When another snooze comes; `None` at the most snoozes (0).
    pub next_snooze_at_ms: Option<u64>,
    pub preroll_free_s: u32,
}

impl AdSchedule {
    /// `GET /helix/channels/ads`: `{"data": [{"next_ad_at", "duration", "snooze_count",
    /// "snooze_refresh_at", "preroll_free_time", "last_ad_at"}]}`. Timestamps are Unix seconds,
    /// 0 for none; numbers sent as strings (and an RFC 3339 time) are read too.
    pub fn from_helix(body: &Value) -> Result<Self, String> {
        let d = body["data"]
            .get(0)
            .ok_or("Twitch's ad schedule had no data")?;
        let next_at_ms = epoch_ms(&d["next_ad_at"]);
        Ok(Self {
            next_at_ms,
            next_length_s: next_at_ms
                .and(uint(&d["duration"]))
                .filter(|n| *n > 0)
                .map(clamp32),
            snoozes_left: uint(&d["snooze_count"]).map_or(0, clamp32),
            next_snooze_at_ms: epoch_ms(&d["snooze_refresh_at"]),
            preroll_free_s: uint(&d["preroll_free_time"]).map_or(0, clamp32),
        })
    }
}

/// Snooze Next Ad's answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snoozed {
    pub snoozes_left: u32,
    pub next_snooze_at_ms: Option<u64>,
    pub next_at_ms: Option<u64>,
}

impl Snoozed {
    /// `POST /helix/channels/ads/schedule/snooze`: `{"data": [{"snooze_count",
    /// "snooze_refresh_at", "next_ad_at"}]}`.
    pub fn from_helix(body: &Value) -> Result<Self, String> {
        let d = body["data"]
            .get(0)
            .ok_or("Twitch's snooze answer had no data")?;
        Ok(Self {
            snoozes_left: uint(&d["snooze_count"]).map_or(0, clamp32),
            next_snooze_at_ms: epoch_ms(&d["snooze_refresh_at"]),
            next_at_ms: epoch_ms(&d["next_ad_at"]),
        })
    }
}

/// Why Twitch said no.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdError {
    /// The sign-in lacks `channel:read:ads` or `channel:manage:ads`.
    MissingScope(String),
    /// Twitch refused it as asked: not live, no break coming, no snoozes left (400, 429).
    Refused(String),
    /// Anything else: the network, no sign-in, Twitch's other errors.
    Failed(String),
}

impl AdError {
    pub fn message(&self) -> &str {
        match self {
            Self::MissingScope(m) | Self::Refused(m) | Self::Failed(m) => m,
        }
    }
}

/// What the booth sees: the `ads` event and `GET /ads`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AdState {
    /// Castwright is live. Off air the schedule fields are all `null`.
    pub live: bool,
    pub in_break: bool,
    /// When the running break ends, ms since the Unix epoch; `null` outside a break.
    pub break_ends_at: Option<u64>,
    pub break_length_s: Option<u32>,
    /// Ads Manager ran the break; `null` outside a break.
    pub automatic: Option<bool>,
    /// When Twitch runs the next break, ms since the Unix epoch; `null` when none is
    /// scheduled or it isn't known yet.
    pub next_break_at: Option<u64>,
    pub next_break_length_s: Option<u32>,
    pub snoozes_left: Option<u32>,
    /// When another snooze comes, ms since the Unix epoch; `null` at the most snoozes.
    pub next_snooze_at: Option<u64>,
    /// Pre-roll-free time left, in seconds.
    pub preroll_free_s: Option<u32>,
    /// The Twitch sign-in has the ad scopes. `false`: sign in to Twitch again.
    pub scopes_ok: bool,
    /// Why the schedule couldn't be read, or what the sign-in lacks.
    pub message: Option<String>,
}

/// What [`Ads`] asks the engine to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Read Get Ad Schedule and hand the answer to [`Ads::on_schedule`].
    ReadSchedule,
    /// Put this scene on program.
    Switch(String),
}

/// The ad state and its timers.
#[derive(Debug, Clone)]
pub struct Ads {
    state: AdState,
    /// While a break scene is up: the scene it replaced, and the break scene.
    switched: Option<(String, String)>,
    /// When the schedule is due next; `None` off air.
    read_at: Option<u64>,
    /// A schedule read is out.
    reading: bool,
    /// What the platform's own scope check says (`Err`: what's missing).
    platform_scopes: Result<(), String>,
    /// A Helix call said a scope was missing; cleared by a schedule read that worked.
    helix_scope: Option<String>,
}

impl Default for Ads {
    fn default() -> Self {
        Self::new()
    }
}

impl Ads {
    pub fn new() -> Self {
        Self {
            state: AdState {
                scopes_ok: true,
                ..AdState::default()
            },
            switched: None,
            read_at: None,
            reading: false,
            platform_scopes: Ok(()),
            helix_scope: None,
        }
    }

    pub fn state(&self) -> &AdState {
        &self.state
    }

    /// Seconds left in the running break, rounded up; 0 outside one.
    pub fn remaining_s(&self, now: u64) -> u64 {
        self.state
            .break_ends_at
            .map_or(0, |end| end.saturating_sub(now).div_ceil(1000))
    }

    /// Seconds to the next scheduled break; `None` when there isn't one.
    pub fn next_in_s(&self, now: u64) -> Option<u64> {
        self.state
            .next_break_at
            .map(|at| at.saturating_sub(now) / 1000)
    }

    /// Once a second or so: whether Castwright is live, and the scene on program. Going live
    /// reads the schedule, going off air clears it, a break past its end ends (switching back
    /// from the break scene if program is still on it), and the slow timer comes due.
    pub fn tick(&mut self, now: u64, live: bool, scene: Option<&str>) -> Vec<Effect> {
        let mut out = Vec::new();
        if live != self.state.live {
            self.state.live = live;
            if live {
                self.read_at = Some(now);
            } else {
                self.off_air();
            }
        }
        if self.state.in_break && self.state.break_ends_at.is_some_and(|end| end <= now) {
            self.state.in_break = false;
            self.state.break_ends_at = None;
            self.state.break_length_s = None;
            self.state.automatic = None;
            if let Some((back, to)) = self.switched.take()
                && live
                && scene == Some(to.as_str())
            {
                out.push(Effect::Switch(back));
            }
            if live {
                self.read_at = Some(now);
            }
        }
        if live && !self.reading && self.read_at.is_some_and(|at| now >= at) {
            self.reading = true;
            out.push(Effect::ReadSchedule);
        }
        out
    }

    fn off_air(&mut self) {
        self.state = AdState {
            scopes_ok: self.state.scopes_ok,
            message: self.state.message.take(),
            ..AdState::default()
        };
        self.switched = None;
        self.read_at = None;
    }

    /// A break began. `scene` is program's scene now; `break_scene` the config's.
    pub fn on_break(
        &mut self,
        b: AdBreak,
        now: u64,
        scene: Option<&str>,
        break_scene: Option<&str>,
    ) -> Vec<Effect> {
        let start = b
            .started_at_ms
            .filter(|s| s.abs_diff(now) <= MAX_SKEW_MS)
            .unwrap_or(now);
        let ends = start + u64::from(b.duration_s) * 1000;
        if ends <= now {
            return Vec::new();
        }
        self.state.in_break = true;
        self.state.break_ends_at = Some(self.state.break_ends_at.map_or(ends, |e| e.max(ends)));
        self.state.break_length_s = Some(b.duration_s);
        self.state.automatic = Some(b.automatic);
        // The break the schedule announced is this one: it's no longer next.
        if self.state.next_break_at.is_some_and(|at| at <= ends) {
            self.state.next_break_at = None;
            self.state.next_break_length_s = None;
        }
        let mut out = Vec::new();
        if let (true, None, Some(to), Some(now_on)) =
            (self.state.live, &self.switched, break_scene, scene)
            && now_on != to
        {
            self.switched = Some((now_on.to_string(), to.to_string()));
            out.push(Effect::Switch(to.to_string()));
        }
        out
    }

    /// A switch to the break scene didn't happen (the scene's gone): nothing to switch back.
    pub fn switch_failed(&mut self) {
        self.switched = None;
    }

    /// The schedule read's answer.
    pub fn on_schedule(&mut self, r: Result<AdSchedule, AdError>, now: u64) {
        self.reading = false;
        if !self.state.live {
            return;
        }
        match r {
            Ok(s) => {
                self.helix_scope = None;
                self.state.next_break_at = s.next_at_ms;
                self.state.next_break_length_s = s.next_length_s;
                self.state.snoozes_left = Some(s.snoozes_left);
                self.state.next_snooze_at = s.next_snooze_at_ms;
                self.state.preroll_free_s = Some(s.preroll_free_s);
                self.state.message = None;
                self.read_at = Some(now + SCHEDULE_EVERY_MS);
            }
            Err(AdError::MissingScope(m)) => {
                self.helix_scope = Some(m);
                self.read_at = Some(now + SCHEDULE_EVERY_MS);
            }
            Err(e) => {
                self.state.message = Some(e.message().to_string());
                self.read_at = Some(now + RETRY_MS);
            }
        }
        self.scopes_changed();
    }

    /// A snooze worked: Twitch's answer now, and the rest of the schedule read again.
    pub fn on_snoozed(&mut self, s: Snoozed, now: u64) {
        self.state.snoozes_left = Some(s.snoozes_left);
        self.state.next_snooze_at = s.next_snooze_at_ms;
        if s.next_at_ms.is_some() {
            self.state.next_break_at = s.next_at_ms;
        }
        if self.state.live {
            self.read_at = Some(now);
        }
    }

    /// A Helix call (a snooze) said the sign-in lacks a scope.
    pub fn on_missing_scope(&mut self, message: String) {
        self.helix_scope = Some(message);
        self.scopes_changed();
    }

    /// What the sign-in's own scope check says, each tick (it never touches the network).
    pub fn set_platform_scopes(&mut self, scopes: Result<(), String>) {
        if self.platform_scopes != scopes {
            self.platform_scopes = scopes;
            self.scopes_changed();
        }
    }

    fn scopes_changed(&mut self) {
        let was_ok = self.state.scopes_ok;
        let missing = self
            .platform_scopes
            .as_ref()
            .err()
            .or(self.helix_scope.as_ref());
        self.state.scopes_ok = missing.is_none();
        match missing {
            Some(m) => self.state.message = Some(m.clone()),
            // The scope message goes with the problem.
            None if !was_ok => self.state.message = None,
            None => {}
        }
    }
}

/// A non-negative integer, sent as a number or a string of digits.
fn uint(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// A Unix-seconds time (or an RFC 3339 one) as ms; 0 and absent are `None`.
fn epoch_ms(v: &Value) -> Option<u64> {
    uint(v)
        .or_else(|| {
            v.as_str()
                .and_then(crate::stream_events::parse_rfc3339)
                .and_then(|s| u64::try_from(s).ok())
        })
        .filter(|s| *s > 0)
        .map(|s| s * 1000)
}

fn clamp32(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Twitch's own example `channel.ad_break.begin` notification (EventSub reference).
    const BEGIN: &str = r#"{
        "subscription": {
            "id": "f1c2a387-161a-49f9-a165-0f21d7a4e1c4",
            "type": "channel.ad_break.begin",
            "version": "1",
            "status": "enabled",
            "cost": 0,
            "condition": {"broadcaster_user_id": "1337"},
            "transport": {"method": "webhook", "callback": "https://example.com/webhooks/callback"},
            "created_at": "2019-11-16T10:11:12.634234626Z"
        },
        "event": {
            "duration_seconds": 60,
            "started_at": "2019-11-16T10:11:12.634234626Z",
            "is_automatic": false,
            "broadcaster_user_id": "1337",
            "broadcaster_user_login": "cool_user",
            "broadcaster_user_name": "Cool_User",
            "requester_user_id": "1337",
            "requester_user_login": "cool_user",
            "requester_user_name": "Cool_User"
        }
    }"#;

    /// Twitch's own example Get Ad Schedule answer (API reference).
    const SCHEDULE: &str = r#"{"data": [{
        "next_ad_at": 1690931298, "last_ad_at": 1690930398, "duration": 60,
        "preroll_free_time": 90, "snooze_count": 1, "snooze_refresh_at": 1690932198
    }]}"#;

    /// Twitch's own example Snooze Next Ad answer (API reference).
    const SNOOZE: &str = r#"{"data": [{
        "snooze_count": 1, "snooze_refresh_at": 1690932198, "next_ad_at": 1690931298
    }]}"#;

    const T0: u64 = 1_690_931_000_000;

    #[test]
    fn twitchs_example_break_parses() {
        let v: Value = serde_json::from_str(BEGIN).unwrap();
        let b = AdBreak::from_event(&v["event"]).unwrap();
        assert_eq!(b.duration_s, 60);
        assert!(!b.automatic);
        // 2019-11-16T10:11:12Z
        assert_eq!(b.started_at_ms, Some(1_573_899_072_000));
        // A length sent as a string, an automatic break, and one with no length at all.
        let s = AdBreak::from_event(&json!({"duration_seconds": "90", "is_automatic": true,
                                            "started_at": "nope"}))
        .unwrap();
        assert_eq!(
            (s.duration_s, s.automatic, s.started_at_ms),
            (90, true, None)
        );
        assert_eq!(AdBreak::from_event(&json!({"started_at": "x"})), None);
        assert_eq!(AdBreak::from_event(&json!({"duration_seconds": 0})), None);
    }

    #[test]
    fn twitchs_example_schedule_and_snooze_parse() {
        let s = AdSchedule::from_helix(&serde_json::from_str(SCHEDULE).unwrap()).unwrap();
        assert_eq!(
            s,
            AdSchedule {
                next_at_ms: Some(1_690_931_298_000),
                next_length_s: Some(60),
                snoozes_left: 1,
                next_snooze_at_ms: Some(1_690_932_198_000),
                preroll_free_s: 90,
            }
        );
        let n = Snoozed::from_helix(&serde_json::from_str(SNOOZE).unwrap()).unwrap();
        assert_eq!(
            n,
            Snoozed {
                snoozes_left: 1,
                next_snooze_at_ms: Some(1_690_932_198_000),
                next_at_ms: Some(1_690_931_298_000),
            }
        );
    }

    #[test]
    fn nothing_scheduled_is_none_not_1970() {
        let s = AdSchedule::from_helix(&json!({"data": [{
            "next_ad_at": 0, "last_ad_at": 0, "duration": 60, "preroll_free_time": 0,
            "snooze_count": 3, "snooze_refresh_at": 0}]}))
        .unwrap();
        assert_eq!(s.next_at_ms, None);
        assert_eq!(s.next_length_s, None, "no break, no length");
        assert_eq!(s.next_snooze_at_ms, None, "at the most snoozes");
        assert_eq!((s.snoozes_left, s.preroll_free_s), (3, 0));
        // Strings, and an RFC 3339 time, as some answers have them.
        let s = AdSchedule::from_helix(&json!({"data": [{
            "next_ad_at": "2023-08-01T23:08:18+00:00", "duration": "30",
            "snooze_count": "2", "snooze_refresh_at": "", "preroll_free_time": "0"}]}))
        .unwrap();
        assert_eq!(s.next_at_ms, Some(1_690_931_298_000));
        assert_eq!(s.next_length_s, Some(30));
        assert_eq!(s.snoozes_left, 2);
        assert!(AdSchedule::from_helix(&json!({"data": []})).is_err());
    }

    fn schedule(next_at_ms: u64) -> AdSchedule {
        AdSchedule {
            next_at_ms: Some(next_at_ms),
            next_length_s: Some(90),
            snoozes_left: 3,
            next_snooze_at_ms: None,
            preroll_free_s: 120,
        }
    }

    fn brk(start: u64, s: u32) -> AdBreak {
        AdBreak {
            started_at_ms: Some(start),
            duration_s: s,
            automatic: true,
        }
    }

    #[test]
    fn schedule_is_read_on_going_live_on_the_timer_and_never_off_air() {
        let mut a = Ads::new();
        assert!(
            a.tick(T0, false, Some("main")).is_empty(),
            "off air: no read"
        );
        assert_eq!(a.tick(T0, true, Some("main")), vec![Effect::ReadSchedule]);
        assert!(
            a.tick(T0 + 1000, true, Some("main")).is_empty(),
            "one read out at a time"
        );
        a.on_schedule(Ok(schedule(T0 + 600_000)), T0 + 1000);
        let s = a.state();
        assert_eq!(s.next_break_at, Some(T0 + 600_000));
        assert_eq!((s.snoozes_left, s.preroll_free_s), (Some(3), Some(120)));
        assert_eq!(a.next_in_s(T0 + 1000), Some(599));
        assert!(
            a.tick(T0 + SCHEDULE_EVERY_MS, true, Some("main"))
                .is_empty()
        );
        assert_eq!(
            a.tick(T0 + 1000 + SCHEDULE_EVERY_MS, true, Some("main")),
            vec![Effect::ReadSchedule],
            "the slow timer"
        );
        // A failed read comes back sooner.
        a.on_schedule(
            Err(AdError::Failed("network".into())),
            T0 + 1000 + SCHEDULE_EVERY_MS,
        );
        assert_eq!(a.state().message.as_deref(), Some("network"));
        assert_eq!(
            a.tick(T0 + 1000 + SCHEDULE_EVERY_MS + RETRY_MS, true, Some("main")),
            vec![Effect::ReadSchedule]
        );
        // Off air: cleared, and nothing read, however long.
        assert!(a.tick(T0 + 10_000_000, false, Some("main")).is_empty());
        a.on_schedule(Ok(schedule(T0 + 20_000_000)), T0 + 10_000_000);
        assert_eq!(
            a.state().next_break_at,
            None,
            "a read that lands off air is dropped"
        );
        assert_eq!(a.state().snoozes_left, None);
        assert!(!a.state().live);
        assert!(a.tick(T0 + 99_000_000, false, Some("main")).is_empty());
    }

    #[test]
    fn a_break_counts_down_ends_on_the_clock_and_reads_the_schedule_again() {
        let mut a = Ads::new();
        a.tick(T0, true, Some("main"));
        a.on_schedule(Ok(schedule(T0 + 60_000)), T0);
        assert!(
            a.on_break(brk(T0 + 60_000, 90), T0 + 60_500, Some("main"), None)
                .is_empty(),
            "no break scene: program stays"
        );
        let s = a.state().clone();
        assert!(s.in_break);
        assert_eq!(s.break_ends_at, Some(T0 + 150_000));
        assert_eq!((s.break_length_s, s.automatic), (Some(90), Some(true)));
        assert_eq!(s.next_break_at, None, "the scheduled break is this one");
        assert_eq!(a.remaining_s(T0 + 60_500), 90);
        assert_eq!(a.remaining_s(T0 + 149_001), 1);
        assert!(a.tick(T0 + 149_999, true, Some("main")).is_empty());
        assert_eq!(
            a.tick(T0 + 150_000, true, Some("main")),
            vec![Effect::ReadSchedule]
        );
        let s = a.state();
        assert!(!s.in_break);
        assert_eq!(
            (s.break_ends_at, s.break_length_s, s.automatic),
            (None, None, None)
        );
        assert_eq!(a.remaining_s(T0 + 150_000), 0);
    }

    #[test]
    fn a_skewed_or_late_start_is_handled() {
        let mut a = Ads::new();
        a.tick(T0, true, None);
        // Twitch's clock an hour off: the break starts now.
        a.on_break(brk(T0 - 3_600_000, 30), T0, None, None);
        assert_eq!(a.state().break_ends_at, Some(T0 + 30_000));
        // A notification for a break already over changes nothing.
        let mut b = Ads::new();
        b.tick(T0, true, None);
        b.on_break(brk(T0 - 40_000, 30), T0, None, None);
        assert!(!b.state().in_break);
    }

    /// Live on `scene`, the first schedule read answered.
    fn live(scene: &str) -> Ads {
        let mut a = Ads::new();
        assert_eq!(a.tick(T0, true, Some(scene)), vec![Effect::ReadSchedule]);
        a.on_schedule(Ok(schedule(T0 + 9_000_000)), T0);
        a
    }

    #[test]
    fn the_break_scene_comes_up_and_goes_back() {
        let mut a = live("bench");
        assert_eq!(
            a.on_break(brk(T0, 60), T0, Some("bench"), Some("brb")),
            vec![Effect::Switch("brb".into())]
        );
        assert_eq!(
            a.tick(T0 + 60_000, true, Some("brb")),
            vec![Effect::Switch("bench".into()), Effect::ReadSchedule]
        );
    }

    #[test]
    fn a_scene_change_during_the_break_is_left_alone() {
        let mut a = live("bench");
        a.on_break(brk(T0, 60), T0, Some("bench"), Some("brb"));
        // The streamer cut to the overhead mid-break.
        assert_eq!(
            a.tick(T0 + 60_000, true, Some("overhead")),
            vec![Effect::ReadSchedule],
            "no switch back"
        );
        // Already on the break scene: nothing to switch, nothing to switch back.
        let mut b = live("brb");
        assert!(
            b.on_break(brk(T0, 60), T0, Some("brb"), Some("brb"))
                .is_empty()
        );
        assert_eq!(
            b.tick(T0 + 60_000, true, Some("brb")),
            vec![Effect::ReadSchedule]
        );
        // Off air, program is never touched.
        let mut c = Ads::new();
        assert!(
            c.on_break(brk(T0, 60), T0, Some("bench"), Some("brb"))
                .is_empty()
        );
    }

    #[test]
    fn a_snooze_moves_the_break_and_reads_again() {
        let mut a = Ads::new();
        a.tick(T0, true, None);
        a.on_schedule(Ok(schedule(T0 + 60_000)), T0);
        assert!(a.tick(T0 + 1000, true, None).is_empty());
        a.on_snoozed(
            Snoozed {
                snoozes_left: 2,
                next_snooze_at_ms: Some(T0 + 3_600_000),
                next_at_ms: Some(T0 + 360_000),
            },
            T0 + 1000,
        );
        let s = a.state();
        assert_eq!(
            (s.snoozes_left, s.next_snooze_at, s.next_break_at),
            (Some(2), Some(T0 + 3_600_000), Some(T0 + 360_000))
        );
        assert_eq!(a.tick(T0 + 1000, true, None), vec![Effect::ReadSchedule]);
    }

    #[test]
    fn missing_scopes_say_so_until_a_read_works() {
        let mut a = Ads::new();
        assert!(a.state().scopes_ok);
        a.set_platform_scopes(Err("sign in to Twitch again".into()));
        assert!(!a.state().scopes_ok);
        assert_eq!(
            a.state().message.as_deref(),
            Some("sign in to Twitch again")
        );
        a.set_platform_scopes(Ok(()));
        assert!(a.state().scopes_ok);
        assert_eq!(a.state().message, None);
        // Twitch itself said so (the scope check didn't know).
        a.tick(T0, true, None);
        a.on_schedule(
            Err(AdError::MissingScope("missing channel:read:ads".into())),
            T0,
        );
        assert!(!a.state().scopes_ok);
        assert_eq!(
            a.tick(T0 + RETRY_MS, true, None),
            vec![],
            "not hammered: the slow timer"
        );
        a.tick(T0 + SCHEDULE_EVERY_MS, true, None);
        a.on_schedule(Ok(schedule(T0 + 9_000_000)), T0 + SCHEDULE_EVERY_MS);
        assert!(a.state().scopes_ok);
    }

    #[test]
    fn the_break_scene_must_be_a_scene() {
        let main = Id::new("main");
        let brb = Id::new("brb");
        let scenes = [&main, &brb];
        assert!(AdsConfig::default().problems(&scenes).is_empty());
        let ok = AdsConfig {
            break_scene: Some("brb".into()),
        };
        assert!(ok.problems(&scenes).is_empty());
        let bad = AdsConfig {
            break_scene: Some("lunch".into()),
        };
        assert_eq!(
            bad.problems(&scenes),
            vec!["`[ads] break_scene` names unknown scene `lunch`".to_string()]
        );
        // Through the whole config: checked when it loads, and kept when it's saved.
        let text = |scene: &str| {
            format!(
                "schema_version = 1\n[[scene]]\nid = \"main\"\nname = \"Main\"\n[[scene]]\nid = \"brb\"\nname = \"BRB\"\n\
                 [ads]\nbreak_scene = \"{scene}\"\n"
            )
        };
        let c = crate::config::Config::from_toml(&text("brb")).unwrap();
        assert_eq!(c.ads.break_scene.as_deref(), Some("brb"));
        assert!(c.to_toml().unwrap().contains("[ads]"));
        let e = crate::config::Config::from_toml(&text("lunch")).unwrap_err();
        assert!(e.to_string().contains("unknown scene `lunch`"), "{e}");
        let c: AdsConfig = toml::from_str(r#"break_scene = "brb""#).unwrap();
        assert_eq!(c, ok);
        assert!(toml::from_str::<AdsConfig>("brake_scene = 1").is_err());
    }
}

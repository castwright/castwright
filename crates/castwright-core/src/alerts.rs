// SPDX-License-Identifier: AGPL-3.0-or-later
//! The alert box's config (#223): `[alerts]`, one table per kind of stream event.
//!
//! ```toml
//! [alerts]
//! gap_ms = 800                 # quiet time between two alerts
//!
//! [alerts.kinds.cheer]
//! enabled = true               # every kind is off until it's turned on here
//! min = 100                    # bits; see `KindConfig::min` for the other kinds' units
//! template = "{user} cheered {bits} bits!"
//! sound = "/home/me/sounds/cheer.ogg"   # a local file; no remote media
//! volume = 0.8
//! duration_ms = 7000
//! ```
//!
//! Every kind is off by default, so the native box can run beside another alert source and
//! take over one kind at a time. This module only decides *whether* an event makes an alert
//! and *what it says*; the queue that plays them one at a time lives in the API
//! (`castwright_api::alerts`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::stream_events::{Amount, Kind, StreamEvent};

/// How long an alert stays up when its kind doesn't say.
pub const DEFAULT_DURATION_MS: u64 = 7000;
/// The quiet time between alerts when `[alerts]` doesn't say.
pub const DEFAULT_GAP_MS: u64 = 800;
/// The shortest and longest an alert may stay up.
pub const DURATION_RANGE_MS: std::ops::RangeInclusive<u64> = 1000..=60_000;
/// The longest a template may be.
pub const MAX_TEMPLATE: usize = 200;

/// `[alerts]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AlertsConfig {
    /// Quiet time between two alerts, in milliseconds (default [`DEFAULT_GAP_MS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_ms: Option<u64>,
    /// One table per kind (`follow`, `sub`, `gift`, `cheer`, `super_chat`, …). A kind with
    /// no table is off.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kinds: BTreeMap<Kind, KindConfig>,
    /// `[[alerts.actions]]`: rules that fire a plugin's action for an event (#683), whether
    /// or not its kind is on in the box. See [`crate::event_actions`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<crate::event_actions::ActionRule>,
}

/// One kind's alert.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KindConfig {
    /// Shown in the native box. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// The smallest amount that makes an alert, in the kind's own unit: bits for cheers,
    /// whole units of the event's own currency for money (no conversion: 5 means $5 or ¥5),
    /// subs or memberships for subs and gifts, viewers for raids, the level for hype trains.
    /// Kinds without an amount (follows, redemptions) ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// What the alert says. Placeholders: `{user}`, `{amount}` (said the kind's way),
    /// `{count}`, `{bits}`, `{money}`, `{viewers}`, `{tier}`, `{level}`. Default: one per kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// A local sound file to play with it (ogg, mp3, wav, …). No URL: no remote media.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<PathBuf>,
    /// The sound's volume, 0 to 1 (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f32>,
    /// How long it stays up (default [`DEFAULT_DURATION_MS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl AlertsConfig {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn gap_ms(&self) -> u64 {
        self.gap_ms.unwrap_or(DEFAULT_GAP_MS).min(10_000)
    }

    /// `kind`'s table, if it's turned on.
    pub fn enabled(&self, kind: Kind) -> Option<&KindConfig> {
        self.kinds.get(&kind).filter(|k| k.enabled)
    }

    /// Whether `e` makes an alert: its kind is on and it meets the minimum. Hidden events
    /// and refunds never do. `replay`: asked for by hand, so the minimum doesn't apply.
    pub fn wants(&self, e: &StreamEvent, replay: bool) -> bool {
        if e.hidden || e.refund || is_gift_recipient(e) {
            return false;
        }
        let Some(k) = self.enabled(e.kind) else {
            return false;
        };
        replay
            || match (k.min, amount_value(e)) {
                (Some(min), Some(v)) => v >= min,
                _ => true,
            }
    }

    /// What problems the `[alerts]` table has, in plain words.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (kind, k) in &self.kinds {
            let name = kind_name(*kind);
            if let Some(d) = k.duration_ms
                && !DURATION_RANGE_MS.contains(&d)
            {
                out.push(format!(
                    "alerts.kinds.{name}.duration_ms is {d}; it must be {} to {}",
                    DURATION_RANGE_MS.start(),
                    DURATION_RANGE_MS.end()
                ));
            }
            if let Some(v) = k.volume
                && !(0.0..=1.0).contains(&v)
            {
                out.push(format!(
                    "alerts.kinds.{name}.volume is {v}; it must be 0 to 1"
                ));
            }
            if let Some(t) = &k.template
                && t.chars().count() > MAX_TEMPLATE
            {
                out.push(format!(
                    "alerts.kinds.{name}.template is longer than {MAX_TEMPLATE} characters"
                ));
            }
            if let Some(s) = &k.sound {
                let text = s.to_string_lossy();
                if text.contains("://") {
                    out.push(format!(
                        "alerts.kinds.{name}.sound must be a local file, not a URL"
                    ));
                } else if !s.is_absolute() {
                    out.push(format!(
                        "alerts.kinds.{name}.sound must be an absolute path"
                    ));
                }
            }
        }
        out.extend(crate::event_actions::problems(&self.actions));
        out
    }
}

impl KindConfig {
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
            .unwrap_or(DEFAULT_DURATION_MS)
            .clamp(*DURATION_RANGE_MS.start(), *DURATION_RANGE_MS.end())
    }

    pub fn volume(&self) -> f32 {
        self.volume.unwrap_or(1.0).clamp(0.0, 1.0)
    }
}

/// A kind as the config and the API write it (`super_chat`).
pub fn kind_name(kind: Kind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A sub or membership someone was gifted (#254): the gift's own event already made the
/// alert, so a gift of 10 is one alert, not 11.
fn is_gift_recipient(e: &StreamEvent) -> bool {
    e.gifted
}

/// `e`'s amount as one number in its kind's unit (see [`KindConfig::min`]).
pub fn amount_value(e: &StreamEvent) -> Option<f64> {
    Some(match e.amount.as_ref()? {
        Amount::Bits { bits } => *bits as f64,
        Amount::Money { micros, .. } => *micros as f64 / 1_000_000.0,
        Amount::Subs { count, .. } => f64::from(*count),
        Amount::Viewers { viewers } => *viewers as f64,
        Amount::HypeTrain { level, .. } => f64::from(*level),
    })
}

/// The template a kind uses when the config gives none.
pub fn default_template(kind: Kind) -> &'static str {
    use Kind::*;
    match kind {
        Follow => "{user} followed",
        Sub => "{user} subscribed",
        Resub => "{user} resubscribed",
        Gift => "{user} gifted {count} subs",
        Cheer => "{user} cheered {bits} bits",
        SuperChat => "{user} sent a Super Chat: {money}",
        SuperSticker => "{user} sent a Super Sticker: {money}",
        Member => "{user} became a member",
        MemberMilestone => "{user}: {count} months a member",
        MemberGift => "{user} gifted {count} memberships",
        Raid => "{user} is raiding with {viewers} viewers",
        Redemption => "{user} redeemed a reward",
        HypeTrain => "Hype train: level {level}",
        Charity => "{user} gave {money} to charity",
        Donation => "{user} tipped {money}",
        Purchase => "{user} made a purchase",
    }
}

/// Money said plainly: `$5.00`, `€3.50`, `¥500`, `12.00 CHF`.
pub fn money(micros: u64, currency: &str) -> String {
    let (symbol, decimals) = match currency.to_ascii_uppercase().as_str() {
        "USD" | "CAD" | "AUD" | "NZD" => ("$", 2),
        "EUR" => ("€", 2),
        "GBP" => ("£", 2),
        "JPY" => ("¥", 0),
        "KRW" => ("₩", 0),
        _ => ("", 2),
    };
    let units = micros as f64 / 1_000_000.0;
    let n = format!("{units:.decimals$}");
    if symbol.is_empty() {
        format!("{n} {}", currency.to_ascii_uppercase())
    } else {
        format!("{symbol}{n}")
    }
}

/// The template `e` uses when the config gives none: its kind's, except that YouTube calls a
/// follow a subscribe (#546).
pub fn default_template_for(e: &StreamEvent) -> &'static str {
    match (e.kind, e.platform) {
        (Kind::Follow, crate::stream_events::Platform::Youtube) => "{user} subscribed",
        (k, _) => default_template(k),
    }
}

/// What `e`'s alert says, from `template` (or the kind's default).
pub fn render(template: Option<&str>, e: &StreamEvent) -> String {
    let t = template.unwrap_or_else(|| default_template_for(e));
    let mut vals: Vec<(&str, String)> = vec![("user", e.user.shown().to_owned())];
    match &e.amount {
        Some(Amount::Bits { bits }) => {
            vals.push(("bits", bits.to_string()));
            vals.push(("amount", format!("{bits} bits")));
        }
        Some(Amount::Money { micros, currency }) => {
            let m = money(*micros, currency);
            vals.push(("money", m.clone()));
            vals.push(("amount", m));
        }
        Some(Amount::Subs { count, tier }) => {
            vals.push(("count", count.to_string()));
            vals.push(("amount", count.to_string()));
            vals.push(("tier", tier.clone().unwrap_or_default()));
        }
        Some(Amount::Viewers { viewers }) => {
            vals.push(("viewers", viewers.to_string()));
            vals.push(("amount", viewers.to_string()));
        }
        Some(Amount::HypeTrain { level, .. }) => {
            vals.push(("level", level.to_string()));
            vals.push(("amount", level.to_string()));
        }
        None => {}
    }
    // One pass, so a name with `{bits}` in it stays a name.
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let key = &after[..close];
                match vals.iter().find(|(k, _)| *k == key) {
                    Some((_, v)) => out.push_str(v),
                    // A placeholder this event has no value for says nothing.
                    None if KEYS.contains(&key) => {}
                    None => {
                        out.push('{');
                        out.push_str(key);
                        out.push('}');
                    }
                }
                rest = &after[close + 1..];
            }
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

const KEYS: &[&str] = &[
    "user", "amount", "count", "bits", "money", "viewers", "tier", "level",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_events::{Platform, User};

    #[test]
    fn a_youtube_follow_is_a_subscribe() {
        let mut e: StreamEvent = serde_json::from_value(serde_json::json!({
            "at": "2026-12-15T20:00:00Z", "platform": "youtube", "kind": "follow",
            "user": {"display": "Fan"}
        }))
        .unwrap();
        assert_eq!(render(None, &e), "Fan subscribed");
        e.platform = Platform::Twitch;
        assert_eq!(render(None, &e), "Fan followed");
        assert_eq!(render(Some("hi {user}"), &e), "hi Fan");
    }

    fn ev(kind: Kind, amount: Option<Amount>) -> StreamEvent {
        StreamEvent {
            id: 1,
            platform_id: None,
            at: "2026-12-06T20:00:00Z".into(),
            platform: Platform::Twitch,
            kind,
            user: User {
                display: "Alice".into(),
                ..User::default()
            },
            amount,
            usd_cents: None,
            message: None,
            gifter_total: None,
            test: false,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
            gifted: false,
            gift_platform_id: None,
            gift_of: None,
            reward: None,
        }
    }

    fn cfg(toml_text: &str) -> AlertsConfig {
        #[derive(Deserialize)]
        struct W {
            alerts: AlertsConfig,
        }
        toml::from_str::<W>(toml_text).unwrap().alerts
    }

    #[test]
    fn every_kind_is_off_by_default() {
        let c = AlertsConfig::default();
        assert!(!c.wants(&ev(Kind::Follow, None), false));
        let c = cfg("[alerts.kinds.follow]\ntemplate = \"hi\"\n");
        assert!(!c.wants(&ev(Kind::Follow, None), false));
        let c = cfg("[alerts.kinds.follow]\nenabled = true\n");
        assert!(c.wants(&ev(Kind::Follow, None), false));
        assert!(!c.wants(&ev(Kind::Sub, None), false));
    }

    #[test]
    fn a_gift_recipients_sub_makes_no_alert() {
        let c = cfg("[alerts.kinds.sub]\nenabled = true\n[alerts.kinds.gift]\nenabled = true\n");
        let mut got = ev(Kind::Sub, None);
        assert!(c.wants(&got, false));
        got.gifted = true;
        assert!(!c.wants(&got, false), "the gift itself is the alert");
        assert!(!c.wants(&got, true));
    }

    #[test]
    fn minimums_filter_but_not_a_replay() {
        let c = cfg("[alerts.kinds.cheer]\nenabled = true\nmin = 100\n\
                     [alerts.kinds.super_chat]\nenabled = true\nmin = 5\n");
        let cheer = |bits| ev(Kind::Cheer, Some(Amount::Bits { bits }));
        assert!(!c.wants(&cheer(99), false));
        assert!(c.wants(&cheer(100), false));
        assert!(c.wants(&cheer(1), true));
        let sc = |micros| {
            ev(
                Kind::SuperChat,
                Some(Amount::Money {
                    micros,
                    currency: "USD".into(),
                }),
            )
        };
        assert!(!c.wants(&sc(4_990_000), false));
        assert!(c.wants(&sc(5_000_000), false));
        let mut hidden = cheer(500);
        hidden.hidden = true;
        assert!(!c.wants(&hidden, true));
        let mut refund = cheer(500);
        refund.refund = true;
        assert!(!c.wants(&refund, true), "a refund never alerts");
    }

    #[test]
    fn templates_fill_in_and_leave_names_alone() {
        let gift = ev(
            Kind::Gift,
            Some(Amount::Subs {
                count: 20,
                tier: None,
            }),
        );
        assert_eq!(render(None, &gift), "Alice gifted 20 subs");
        let mut odd = ev(Kind::Cheer, Some(Amount::Bits { bits: 100 }));
        odd.user.display = "{bits}".into();
        assert_eq!(render(None, &odd), "{bits} cheered 100 bits");
        assert_eq!(
            render(Some("{user}! {nope} {money}"), &odd),
            "{bits}! {nope} "
        );
        assert_eq!(render(Some("open { brace"), &odd), "open { brace");
    }

    #[test]
    fn money_is_said_plainly() {
        assert_eq!(money(5_000_000, "USD"), "$5.00");
        assert_eq!(money(500_000_000, "JPY"), "¥500");
        assert_eq!(money(12_000_000, "chf"), "12.00 CHF");
    }

    #[test]
    fn problems_are_named() {
        let c = cfg("[alerts.kinds.raid]\nduration_ms = 5\nvolume = 2.0\n\
                     sound = \"https://example.com/a.mp3\"\n\
                     [alerts.kinds.sub]\nsound = \"relative.ogg\"\n");
        let p = c.problems();
        assert_eq!(p.len(), 4, "{p:?}");
        assert!(p.iter().any(|s| s.contains("not a URL")));
        assert!(p.iter().any(|s| s.contains("absolute")));
    }
}

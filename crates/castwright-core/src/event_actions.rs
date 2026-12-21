// SPDX-License-Identifier: AGPL-3.0-or-later
//! Event rules (#683): a stream event fires an action a plugin offers, beside (or instead of)
//! the native alert box.
//!
//! ```toml
//! [[alerts.actions]]
//! id = "sub-explosion"           # optional; named in logs and in the plugin's `trigger`
//! kind = "sub"                   # one stream event kind, as `[alerts.kinds.*]` names them
//! platform = "twitch"            # optional: twitch, youtube or external
//! min = 1                        # optional: the kind's own unit, as `[alerts.kinds.*].min`
//! tier = "Tier 3"                # optional, subs and memberships: "Tier 3", "3" or "3000"
//! gifted = true                  # optional, sub and member: only gifted ones (see below)
//! reward = "Hydrate"             # optional, redemptions: the reward's id or its title
//! plugin = "spritewright"
//! action = "emotes.explode"
//! params = { emote = "{user_login}", count = "{count}" }
//! ```
//!
//! **Filters.** Every filter given has to hold. `min` works as it does for the alert box.
//! `gifted`: a sub or membership someone gifted makes its own event beside the gift's, so by
//! default a rule skips those (a gift of 10 fires once, on the `gift`); `gifted = true` fires
//! only on them. `reward` matches the reward's id exactly or its title ignoring case.
//!
//! **Params.** Any TOML value; strings can name the event's values in braces. A string that is
//! exactly one placeholder takes the value's own type, so `count = "{count}"` sends a number.
//! One that's part of a longer string is filled in as text. A whole-string placeholder the
//! event has no value for leaves its field out, so the plugin's default applies. The values
//! are in [`PLACEHOLDERS`]. `{message}` is the viewer's own words: a plugin gets them only when
//! a rule names them.
//!
//! Hidden events and refunds never fire a rule. Test events do, with `trigger.test` set, so a
//! rule can be tried before it goes on air.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::alerts::{amount_value, money};
use crate::stream_events::{Amount, Kind, Platform, StreamEvent};

/// The most rules `[alerts]` may hold.
pub const MAX_RULES: usize = 100;

/// Every placeholder a rule's params can name.
pub const PLACEHOLDERS: &[&str] = &[
    "event_id",
    "kind",
    "platform",
    "user",
    "user_id",
    "user_login",
    "amount",
    "count",
    "bits",
    "money",
    "micros",
    "currency",
    "viewers",
    "tier",
    "level",
    "reward",
    "reward_id",
    "message",
    "test",
];

/// One `[[alerts.actions]]` rule.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionRule {
    /// A name for logs and for the plugin. Default: `<kind>-<n>`, `n` counting from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// On by default; `enabled = false` keeps a rule without firing it.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// The event kind, as text, so a typo is a config problem and not a parse error.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gifted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward: Option<String>,
    pub plugin: String,
    pub action: String,
    /// What the action gets. Default `{}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl ActionRule {
    /// The rule's name: its `id`, else `<kind>-<n>` from its place in the list.
    pub fn name(&self, index: usize) -> String {
        match &self.id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => format!("{}-{}", self.kind, index + 1),
        }
    }

    /// The kind it names, if it's a real one.
    pub fn kind(&self) -> Option<Kind> {
        serde_json::from_value(Value::String(self.kind.clone())).ok()
    }

    /// Whether `e` fires this rule.
    pub fn matches(&self, e: &StreamEvent) -> bool {
        if !self.enabled || e.hidden || e.refund {
            return false;
        }
        if self.kind() != Some(e.kind) {
            return false;
        }
        if let Some(p) = &self.platform
            && parse_platform(p) != Some(e.platform)
        {
            return false;
        }
        if e.gifted != self.gifted.unwrap_or(false) {
            return false;
        }
        if let Some(min) = self.min
            && amount_value(e).is_none_or(|v| v < min)
        {
            return false;
        }
        if let Some(want) = &self.tier {
            let have = match &e.amount {
                Some(Amount::Subs { tier: Some(t), .. }) => t,
                _ => return false,
            };
            if norm_tier(want) != norm_tier(have) {
                return false;
            }
        }
        if let Some(want) = &self.reward {
            let Some(r) = &e.reward else { return false };
            let by_id = r.id.as_deref() == Some(want.as_str());
            let by_title = r
                .title
                .as_deref()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case(want.trim()));
            if !(by_id || by_title) {
                return false;
            }
        }
        true
    }

    /// The params the plugin gets for `e`: the rule's, with placeholders filled in.
    pub fn params_for(&self, e: &StreamEvent) -> Value {
        let vals = values(e);
        match &self.params {
            None => Value::Object(Map::new()),
            Some(p) => fill(p, &vals).unwrap_or_else(|| Value::Object(Map::new())),
        }
    }

    /// What's wrong with this rule, each said in full. `at` is where it is in the config.
    pub fn problems(&self, at: &str) -> Vec<String> {
        let mut out = Vec::new();
        let kind = self.kind();
        if kind.is_none() {
            out.push(format!(
                "{at}.kind `{}` isn't a stream event kind; it's one of {}",
                self.kind,
                all_kinds().join(", ")
            ));
        }
        if let Some(p) = &self.platform
            && parse_platform(p).is_none()
        {
            out.push(format!(
                "{at}.platform `{p}` isn't twitch, youtube or external"
            ));
        }
        if !valid_plugin_id(&self.plugin) {
            out.push(format!(
                "{at}.plugin `{}` isn't a plugin id (a-z, 0-9 and -, at most 40)",
                self.plugin
            ));
        }
        if !valid_action_id(&self.action) {
            out.push(format!(
                "{at}.action `{}` isn't an action id (a-z, 0-9, . and -, at most 40)",
                self.action
            ));
        }
        if let Some(id) = &self.id
            && (id.is_empty() || id.chars().count() > 64)
        {
            out.push(format!("{at}.id must be 1 to 64 characters"));
        }
        if let Some(k) = kind {
            use Kind::*;
            if self.min.is_some() && matches!(k, Follow | Redemption) {
                out.push(format!("{at}.min: a {} has no amount", self.kind));
            }
            if self.tier.is_some()
                && !matches!(
                    k,
                    Sub | Resub | Gift | Member | MemberMilestone | MemberGift
                )
            {
                out.push(format!("{at}.tier: a {} has no tier", self.kind));
            }
            if self.gifted == Some(true) && !matches!(k, Sub | Member) {
                out.push(format!(
                    "{at}.gifted: only a sub or a member can be gifted; a {} never is",
                    self.kind
                ));
            }
            if self.reward.is_some() && k != Redemption {
                out.push(format!(
                    "{at}.reward is for redemptions; a {} has no reward",
                    self.kind
                ));
            }
        }
        if let Some(min) = self.min
            && !(min.is_finite() && min >= 0.0)
        {
            out.push(format!("{at}.min must be 0 or more"));
        }
        match &self.params {
            None | Some(Value::Object(_)) => {}
            Some(_) => out.push(format!(
                "{at}.params must be a table, like params = {{ count = \"{{count}}\" }}"
            )),
        }
        if let Some(p) = &self.params
            && has_null(p)
        {
            // TOML has no null, so the config couldn't be saved.
            out.push(format!(
                "{at}.params can't hold null; leave the field out instead"
            ));
        }
        if let Some(p) = &self.params {
            let mut unknown = Vec::new();
            placeholders_in(p, &mut unknown);
            unknown.retain(|k| !PLACEHOLDERS.contains(&k.as_str()));
            unknown.sort();
            unknown.dedup();
            for k in unknown {
                out.push(format!(
                    "{at}.params names `{{{k}}}`, which isn't a value an event has; it's one of {}",
                    PLACEHOLDERS
                        .iter()
                        .map(|p| format!("{{{p}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        out
    }
}

/// What's wrong with a list of rules (`[[alerts.actions]]`), each said in full.
pub fn problems(rules: &[ActionRule]) -> Vec<String> {
    let mut out = Vec::new();
    if rules.len() > MAX_RULES {
        out.push(format!(
            "alerts.actions has {} rules; at most {MAX_RULES}",
            rules.len()
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for (i, r) in rules.iter().enumerate() {
        out.extend(r.problems(&format!("alerts.actions[{i}]")));
        let name = r.name(i);
        if !seen.insert(name.clone()) {
            out.push(format!(
                "alerts.actions: the rule id `{name}` is used twice"
            ));
        }
    }
    out
}

fn all_kinds() -> Vec<String> {
    use Kind::*;
    [
        Follow,
        Sub,
        Resub,
        Gift,
        Cheer,
        SuperChat,
        SuperSticker,
        Member,
        MemberMilestone,
        MemberGift,
        Raid,
        Redemption,
        HypeTrain,
        Charity,
        Donation,
        Purchase,
    ]
    .into_iter()
    .map(crate::alerts::kind_name)
    .collect()
}

fn parse_platform(p: &str) -> Option<Platform> {
    serde_json::from_value(Value::String(p.to_ascii_lowercase())).ok()
}

/// `Tier 3`, `tier3`, `3` and `3000` are the same tier; anything else is compared as text.
fn norm_tier(t: &str) -> String {
    let t = t.trim().to_ascii_lowercase();
    let t = t.strip_prefix("tier").unwrap_or(&t).trim().to_string();
    match t.as_str() {
        "1000" => "1".into(),
        "2000" => "2".into(),
        "3000" => "3".into(),
        _ => t,
    }
}

fn valid_plugin_id(id: &str) -> bool {
    let mut c = id.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit())
        && id.len() <= 40
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn valid_action_id(id: &str) -> bool {
    let mut c = id.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit())
        && id.len() <= 40
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '.')
}

/// The event's values, by placeholder name. A value the event doesn't have is absent.
pub fn values(e: &StreamEvent) -> Map<String, Value> {
    let mut v = Map::new();
    let mut put = |k: &str, val: Value| {
        v.insert(k.to_string(), val);
    };
    if e.id != 0 {
        put("event_id", e.id.into());
    }
    put("kind", crate::alerts::kind_name(e.kind).into());
    if let Ok(Value::String(p)) = serde_json::to_value(e.platform) {
        put("platform", p.into());
    }
    put("user", e.user.shown().into());
    if !e.user.anonymous {
        if let Some(id) = &e.user.id {
            put("user_id", id.clone().into());
        }
        if let Some(login) = &e.user.login {
            put("user_login", login.clone().into());
        }
    }
    if let Some(a) = amount_value(e) {
        let n = if a.fract() == 0.0 && a.abs() < 9e15 {
            Value::from(a as i64)
        } else {
            Value::from(a)
        };
        put("amount", n);
    }
    match &e.amount {
        Some(Amount::Bits { bits }) => put("bits", (*bits).into()),
        Some(Amount::Money { micros, currency }) => {
            put("money", money(*micros, currency).into());
            put("micros", (*micros).into());
            put("currency", currency.to_ascii_uppercase().into());
        }
        Some(Amount::Subs { count, tier }) => {
            put("count", (*count).into());
            if let Some(t) = tier {
                put("tier", t.clone().into());
            }
        }
        Some(Amount::Viewers { viewers }) => put("viewers", (*viewers).into()),
        Some(Amount::HypeTrain { level, .. }) => put("level", (*level).into()),
        None => {}
    }
    if let Some(r) = &e.reward {
        if let Some(t) = &r.title {
            put("reward", t.clone().into());
        }
        if let Some(id) = &r.id {
            put("reward_id", id.clone().into());
        }
    }
    if let Some(m) = &e.message
        && !e.message_removed
    {
        put("message", m.clone().into());
    }
    put("test", e.test.into());
    v
}

/// Fills `p`'s placeholders from `vals`. `None`: a whole-string placeholder with no value,
/// which its parent leaves out.
fn fill(p: &Value, vals: &Map<String, Value>) -> Option<Value> {
    match p {
        Value::String(s) => fill_str(s, vals),
        Value::Array(a) => Some(Value::Array(
            a.iter().filter_map(|x| fill(x, vals)).collect(),
        )),
        Value::Object(o) => Some(Value::Object(
            o.iter()
                .filter_map(|(k, x)| fill(x, vals).map(|x| (k.clone(), x)))
                .collect(),
        )),
        other => Some(other.clone()),
    }
}

fn fill_str(s: &str, vals: &Map<String, Value>) -> Option<Value> {
    // Exactly one placeholder: the value as it is, number or text.
    if let Some(key) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}'))
        && PLACEHOLDERS.contains(&key)
    {
        return vals.get(key).cloned();
    }
    // One pass, so a name with `{bits}` in it stays a name.
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let key = &after[..close];
                match vals.get(key) {
                    Some(Value::String(v)) => out.push_str(v),
                    Some(v) => out.push_str(&v.to_string()),
                    None if PLACEHOLDERS.contains(&key) => {}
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
    Some(Value::String(out))
}

/// Every `{name}` in `p`'s strings that looks like a placeholder (letters and `_` only).
fn has_null(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.iter().any(has_null),
        Value::Object(o) => o.values().any(has_null),
        _ => false,
    }
}

fn placeholders_in(p: &Value, out: &mut Vec<String>) {
    match p {
        Value::String(s) => {
            let mut rest = s.as_str();
            while let Some(open) = rest.find('{') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('}') else { break };
                let key = &after[..close];
                if !key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                    out.push(key.to_string());
                }
                rest = &after[close + 1..];
            }
        }
        Value::Array(a) => a.iter().for_each(|x| placeholders_in(x, out)),
        Value::Object(o) => o.values().for_each(|x| placeholders_in(x, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_events::Reward;
    use serde_json::json;

    fn ev(v: Value) -> StreamEvent {
        let mut base = json!({ "id": 7, "at": "2026-12-20T20:00:00Z", "platform": "twitch" });
        base.as_object_mut()
            .unwrap()
            .extend(v.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn rules(text: &str) -> Vec<ActionRule> {
        #[derive(Deserialize)]
        struct A {
            alerts: crate::alerts::AlertsConfig,
        }
        toml::from_str::<A>(text).unwrap().alerts.actions
    }

    fn one(text: &str) -> ActionRule {
        rules(&format!(
            "[[alerts.actions]]\nplugin = \"spritewright\"\naction = \"emotes.explode\"\n{text}"
        ))
        .remove(0)
    }

    #[test]
    fn kind_and_platform_pick_events() {
        let r = one("kind = \"raid\"\nplatform = \"twitch\"\n");
        let raid = ev(json!({"kind": "raid", "amount": {"viewers": 12},
                             "user": {"id": "41245072", "login": "solder_fumes", "display": "Solder_Fumes"}}));
        assert!(r.matches(&raid));
        let mut yt = raid.clone();
        yt.platform = Platform::Youtube;
        assert!(!r.matches(&yt));
        assert!(!r.matches(&ev(json!({"kind": "follow"}))));
        let mut off = r.clone();
        off.enabled = false;
        assert!(!off.matches(&raid));
        let mut hidden = raid.clone();
        hidden.hidden = true;
        assert!(!r.matches(&hidden));
    }

    #[test]
    fn min_tier_gifted_and_reward_filter() {
        let cheer = |bits: u64| ev(json!({"kind": "cheer", "amount": {"bits": bits}}));
        let r = one("kind = \"cheer\"\nmin = 100\n");
        assert!(!r.matches(&cheer(99)));
        assert!(r.matches(&cheer(100)));

        let sub = |tier: &str, gifted: bool| {
            ev(json!({"kind": "sub", "gifted": gifted, "amount": {"count": 1, "tier": tier}}))
        };
        let r = one("kind = \"sub\"\ntier = \"3\"\n");
        assert!(r.matches(&sub("Tier 3", false)));
        assert!(!r.matches(&sub("Tier 1", false)));
        assert!(
            !r.matches(&sub("Tier 3", true)),
            "a gifted sub is the gift's, by default"
        );
        let r = one("kind = \"sub\"\ngifted = true\ntier = \"3000\"\n");
        assert!(r.matches(&sub("Tier 3", true)));
        assert!(!r.matches(&sub("Tier 3", false)));

        let mut redeem = ev(json!({"kind": "redemption"}));
        let r = one("kind = \"redemption\"\nreward = \"hydrate\"\n");
        assert!(!r.matches(&redeem), "no reward named");
        redeem.reward = Some(Reward {
            id: Some("92af127c".into()),
            title: Some("Hydrate".into()),
        });
        assert!(r.matches(&redeem));
        assert!(one("kind = \"redemption\"\nreward = \"92af127c\"\n").matches(&redeem));
        assert!(!one("kind = \"redemption\"\nreward = \"Stretch\"\n").matches(&redeem));
    }

    #[test]
    fn params_take_the_events_values() {
        let r = one("kind = \"raid\"\n\
             params = { channel = \"{user_id}\", login = \"{user_login}\", count = \"{viewers}\", \
             label = \"{user} brought {viewers}\", fixed = 3, nested = { list = [\"{viewers}\", \"{bits}\"] }, \
             missing = \"{bits}\", literal = \"{not_a_key}\" }\n");
        let raid = ev(json!({"kind": "raid", "amount": {"viewers": 12},
                             "user": {"id": "41245072", "login": "solder_fumes", "display": "Solder_Fumes"}}));
        assert_eq!(
            r.params_for(&raid),
            json!({
                "channel": "41245072",
                "login": "solder_fumes",
                "count": 12,
                "label": "Solder_Fumes brought 12",
                "fixed": 3,
                "nested": { "list": [12] },
                "literal": "{not_a_key}",
            })
        );

        let gift = ev(json!({"kind": "gift", "amount": {"count": 20, "tier": "Tier 1"}}));
        let r = one(
            "kind = \"gift\"\nparams = { n = \"{count}\", tier = \"{tier}\", a = \"{amount}\", t = \"{test}\" }\n",
        );
        assert_eq!(
            r.params_for(&gift),
            json!({ "n": 20, "tier": "Tier 1", "a": 20, "t": false })
        );

        let tip = ev(json!({"kind": "donation", "platform": "external",
                            "amount": {"micros": 5_500_000, "currency": "usd"}, "message": "for the flux"}));
        let r = one(
            "kind = \"donation\"\nparams = { said = \"{money}\", micros = \"{micros}\", amount = \"{amount}\", m = \"{message}\" }\n",
        );
        assert_eq!(
            r.params_for(&tip),
            json!({ "said": "$5.50", "micros": 5_500_000, "amount": 5.5, "m": "for the flux" })
        );

        assert_eq!(one("kind = \"follow\"\n").params_for(&tip), json!({}));
    }

    #[test]
    fn an_anonymous_user_has_no_ids() {
        let gift = ev(json!({"kind": "gift", "amount": {"count": 5},
                             "user": {"id": "1", "login": "x", "display": "x", "anonymous": true}}));
        let r = one("kind = \"gift\"\nparams = { who = \"{user}\", id = \"{user_id}\" }\n");
        assert_eq!(r.params_for(&gift), json!({ "who": "Anonymous" }));
    }

    #[test]
    fn names_default_from_kind_and_place() {
        let rs = rules(
            "[[alerts.actions]]\nkind = \"sub\"\nplugin = \"p\"\naction = \"a\"\n\
             [[alerts.actions]]\nid = \"rain\"\nkind = \"raid\"\nplugin = \"p\"\naction = \"a\"\n",
        );
        assert_eq!(rs[0].name(0), "sub-1");
        assert_eq!(rs[1].name(1), "rain");
        assert!(problems(&rs).is_empty(), "{:?}", problems(&rs));
    }

    /// The example in `docs/alerts.md` is a valid config.
    #[test]
    fn the_docs_example_holds() {
        let doc = include_str!("../../../docs/alerts.md");
        let block = doc
            .split("```toml\n")
            .skip(1)
            .filter_map(|b| b.split("```").next())
            .find(|b| b.contains("[[alerts.actions]]"))
            .expect("an [[alerts.actions]] example in docs/alerts.md");
        let rs = rules(block);
        assert_eq!(rs.len(), 3);
        assert!(problems(&rs).is_empty(), "{:?}", problems(&rs));
        let raid = ev(json!({"kind": "raid", "amount": {"viewers": 12},
                             "user": {"id": "41245072", "login": "solder_fumes", "display": "Solder_Fumes"}}));
        assert!(rs[1].matches(&raid));
        assert_eq!(
            rs[1].params_for(&raid),
            json!({ "channel": "41245072", "login": "solder_fumes", "count": 12 })
        );
    }

    #[test]
    fn problems_are_named() {
        let rs = rules(
            "[[alerts.actions]]\nkind = \"subb\"\nplugin = \"Sprite Wright\"\naction = \"\"\n\
             params = { n = \"{cuont}\" }\n\
             [[alerts.actions]]\nkind = \"follow\"\nmin = 5\nreward = \"x\"\ntier = \"1\"\ngifted = true\n\
             platform = \"kick\"\nplugin = \"p\"\naction = \"a\"\nparams = 3\n\
             [[alerts.actions]]\nid = \"dup\"\nkind = \"sub\"\nplugin = \"p\"\naction = \"a\"\n\
             [[alerts.actions]]\nid = \"dup\"\nkind = \"sub\"\nplugin = \"p\"\naction = \"a\"\n",
        );
        let p = problems(&rs);
        let has = |s: &str| p.iter().any(|x| x.contains(s));
        assert!(has("kind `subb` isn't a stream event kind"), "{p:?}");
        assert!(has("plugin `Sprite Wright` isn't a plugin id"), "{p:?}");
        assert!(has("action `` isn't an action id"), "{p:?}");
        assert!(has("names `{cuont}`"), "{p:?}");
        assert!(
            has("alerts.actions[1].min: a follow has no amount"),
            "{p:?}"
        );
        assert!(has("alerts.actions[1].reward is for redemptions"), "{p:?}");
        assert!(has("alerts.actions[1].tier"), "{p:?}");
        assert!(has("alerts.actions[1].gifted"), "{p:?}");
        assert!(has("platform `kick`"), "{p:?}");
        assert!(has("params must be a table"), "{p:?}");
        assert!(has("`dup` is used twice"), "{p:?}");
        assert_eq!(p.len(), 11, "{p:?}");
    }

    #[test]
    fn null_params_are_refused() {
        let r = ActionRule {
            kind: "sub".into(),
            plugin: "p".into(),
            action: "a".into(),
            params: Some(json!({ "a": { "b": [1, null] } })),
            ..Default::default()
        };
        let p = r.problems("alerts.actions[0]");
        assert_eq!(
            p,
            vec!["alerts.actions[0].params can't hold null; leave the field out instead"]
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch stream info (castwright/castwright#88): the channel's title, category, tags and
//! language, read and set through Helix (`GET`/`PATCH /channels`, scope
//! `channel:manage:broadcast`).
//!
//! Stream events (Phase 2d, #216) need read-only scopes on top: [`EVENT_SCOPES`]. The sign-in
//! asks for all of them. A sign-in made before them keeps setting stream info; events then say
//! "sign in again" and list what's missing ([`Api::event_access`]), read from the token's
//! granted scopes (`/oauth2/validate`) when connecting. Tokens are never logged.
//!
//! Polls (#443) need [`POLL_SCOPE`], a write scope, checked apart from the event scopes: a
//! sign-in from before polls keeps reading events, and a poll says "re-authorize Twitch for
//! polls" ([`Api::poll_access`]). Native polls need Affiliate or Partner; without, the poll
//! counts chat votes instead ([`Api::native_polls`]).
//!
//! Ad breaks (#870) need [`AD_READ_SCOPE`] for the break event and the schedule and
//! [`AD_MANAGE_SCOPE`] for snoozing, checked apart like polls: a sign-in without them keeps
//! everything else, and the ad state says "sign in again" ([`Api::ad_access`]).
//!
//! Raids (#878) need [`RAID_SCOPE`], checked apart like polls: a sign-in without it keeps
//! everything else, and End stream's raid step fails with "sign in to Twitch again"
//! ([`Api::raid_access`]).
//!
//! Stream markers (#687) use the stream info scope, [`MARKER_SCOPE`]: `POST
//! /helix/streams/markers`. A sign-in without it keeps everything else; the marker says why
//! Twitch has none ([`Api::marker_access`]).
//!
//! Signing in: `castwright-engine twitch-login <client-id>`, Twitch's device-code flow. The
//! client is a "Public" application registered in the Twitch developer console, so there's no
//! client secret to keep. Castwright prints a short code; whoever owns the channel enters it at
//! twitch.tv/activate and approves. The client id and refresh token are kept together in the
//! keyring as `castwright/twitch-oauth`; nothing is written to the config. A public client's
//! refresh token works once, so each refresh stores the new one.
//! The desk can start the same sign-in over the API (`accounts.sign-in`, #270; see
//! [`crate::accounts`]).
//!
//! Everything here blocks: callers run it off the async workers.

use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Set the channel's title, category, tags and language. Nothing else.
const STREAM_INFO_SCOPE: &str = "channel:manage:broadcast";

/// Stream markers (#687): Twitch files them under the same scope as stream info.
pub const MARKER_SCOPE: &str = STREAM_INFO_SCOPE;

/// Read-only scopes for stream events and counts (R19, #213): subs and gifts, bits, follows,
/// redemptions, hype trains, goals, charity, and chat removals (to drop a banned user's
/// events). None of them writes to the channel.
pub const EVENT_SCOPES: &[&str] = &[
    "channel:read:subscriptions",
    "bits:read",
    "moderator:read:followers",
    "channel:read:redemptions",
    "channel:read:hype_train",
    "channel:read:goals",
    "channel:read:charity",
    "user:read:chat",
];

/// Run polls (#443): create and end them. Checked apart from [`EVENT_SCOPES`], so a sign-in
/// without it still reads events.
pub const POLL_SCOPE: &str = "channel:manage:polls";

/// Ad breaks (#870): the `channel.ad_break.begin` event and Get Ad Schedule.
pub const AD_READ_SCOPE: &str = "channel:read:ads";
/// Ad breaks (#870): Snooze Next Ad.
pub const AD_MANAGE_SCOPE: &str = "channel:manage:ads";
/// Both ad scopes. Checked apart from [`EVENT_SCOPES`], so a sign-in without them still reads
/// events.
pub const AD_SCOPES: &[&str] = &[AD_READ_SCOPE, AD_MANAGE_SCOPE];

/// Start raids (#878), for End stream's raid step. Checked apart from the rest, like
/// [`POLL_SCOPE`].
pub const RAID_SCOPE: &str = "channel:manage:raids";

/// Everything the sign-in asks for, space-separated as Twitch wants it.
fn scope_param() -> String {
    std::iter::once(STREAM_INFO_SCOPE)
        .chain(EVENT_SCOPES.iter().copied())
        .chain(std::iter::once(POLL_SCOPE))
        .chain(AD_SCOPES.iter().copied())
        .chain(std::iter::once(RAID_SCOPE))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the sign-in can read stream events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventAccess {
    /// Every event scope was granted.
    Ready,
    /// Signed in before the event scopes: these are missing.
    Missing(Vec<&'static str>),
    /// Twitch didn't say which scopes the token has (validate failed).
    Unknown(String),
}

impl EventAccess {
    /// From the scopes a token was granted.
    pub fn from_granted(granted: &[String]) -> Self {
        let missing: Vec<&'static str> = EVENT_SCOPES
            .iter()
            .copied()
            .filter(|s| !granted.iter().any(|g| g == s))
            .collect();
        if missing.is_empty() {
            Self::Ready
        } else {
            Self::Missing(missing)
        }
    }

    /// What to tell whoever's at the desk, or `None` when there's nothing to say.
    pub fn problem(&self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::Missing(m) => Some(format!(
                "sign in to Twitch again to read events (`castwright-engine twitch-login`): this sign-in is missing {}",
                m.join(", ")
            )),
            Self::Unknown(why) => Some(format!(
                "couldn't check the Twitch sign-in's event scopes: {why}"
            )),
        }
    }

    /// For `status`: `{"events": "ready"}`, or why not and what's missing.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Ready => json!({ "events": "ready" }),
            Self::Missing(m) => json!({
                "events": "sign_in_again",
                "missing_scopes": m,
                "message": self.problem(),
            }),
            Self::Unknown(_) => json!({ "events": "unknown", "message": self.problem() }),
        }
    }
}
/// Where the sign-in lives in the keyring.
pub const KEYRING_ACCOUNT: &str = "twitch-oauth";

/// Twitch's own limits, checked before asking it.
const MAX_TITLE: usize = 140;
const MAX_TAGS: usize = 10;
const MAX_TAG: usize = 25;

/// The sign-in kept in the keyring.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub client_id: String,
    pub refresh_token: String,
}

/// Where Twitch answers. Tests point these at a local server.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub id: String,
    pub helix: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            id: "https://id.twitch.tv/oauth2".into(),
            helix: "https://api.twitch.tv/helix".into(),
        }
    }
}

/// What the channel says now.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct ChannelInfo {
    pub title: String,
    /// The category's name (`game_name`); empty when none is set.
    pub category: String,
    pub tags: Vec<String>,
    /// ISO 639-1, or `other`.
    pub language: String,
}

/// A change to the channel's info. Fields left `None` stay as they are.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub title: Option<String>,
    /// A category's name, as Twitch spells it ("Science & Technology"). Empty clears it.
    pub category: Option<String>,
    pub tags: Option<Vec<String>>,
    pub language: Option<String>,
}

impl Update {
    /// Twitch's rules, checked here so the answer says which field is wrong.
    pub fn check(&self) -> Result<(), String> {
        if let Some(t) = &self.title {
            if t.trim().is_empty() {
                return Err("the title can't be empty".into());
            }
            if t.chars().count() > MAX_TITLE {
                return Err(format!("the title is over {MAX_TITLE} characters"));
            }
        }
        if let Some(tags) = &self.tags {
            if tags.len() > MAX_TAGS {
                return Err(format!("Twitch takes at most {MAX_TAGS} tags"));
            }
            for t in tags {
                if t.is_empty() || t.chars().count() > MAX_TAG {
                    return Err(format!("tag `{t}` must be 1 to {MAX_TAG} characters"));
                }
                if !t.chars().all(char::is_alphanumeric) {
                    return Err(format!(
                        "tag `{t}` can only have letters and numbers (no spaces or symbols)"
                    ));
                }
            }
        }
        if let Some(l) = &self.language
            && !(l == "other" || (l.len() == 2 && l.chars().all(|c| c.is_ascii_lowercase())))
        {
            return Err(format!(
                "language `{l}` isn't a two-letter code (like `en`) or `other`"
            ));
        }
        Ok(())
    }
}

/// The `PATCH /channels` body for `u`, with the category already looked up.
fn patch_body(u: &Update, game_id: Option<&str>) -> Value {
    let mut b = serde_json::Map::new();
    if let Some(t) = &u.title {
        b.insert("title".into(), json!(t));
    }
    if let Some(id) = game_id {
        // "" clears the category; "0" also does, but "" is what the docs say.
        b.insert("game_id".into(), json!(id));
    }
    if let Some(tags) = &u.tags {
        b.insert("tags".into(), json!(tags));
    }
    if let Some(l) = &u.language {
        b.insert("broadcaster_language".into(), json!(l));
    }
    Value::Object(b)
}

pub struct Api {
    agent: ureq::Agent,
    endpoints: Endpoints,
    client_id: String,
    token: String,
    broadcaster: String,
    /// The channel's login name, from the same `users` read.
    login: String,
    /// `affiliate`, `partner` or empty (neither), from the same `users` read.
    broadcaster_type: String,
    /// What the token was granted, from `/oauth2/validate` (empty when that failed).
    scopes: Vec<String>,
    events: EventAccess,
}

impl Api {
    /// Sign in with the stored credentials, storing the refresh token Twitch hands back.
    pub fn connect() -> Result<Self, String> {
        let creds = load()?;
        Self::connect_with(Endpoints::default(), creds, |c| {
            crate::secrets::store_sign_in(
                KEYRING_ACCOUNT,
                &serde_json::to_string(c).map_err(|e| e.to_string())?,
            )
        })
    }

    /// [`Self::connect`] against `endpoints`, with `keep` storing the rotated credentials.
    pub fn connect_with(
        endpoints: Endpoints,
        creds: Credentials,
        keep: impl FnOnce(&Credentials) -> Result<(), String>,
    ) -> Result<Self, String> {
        let agent = agent();
        let r = agent.post(format!("{}/token", endpoints.id)).send_form([
            ("client_id", creds.client_id.as_str()),
            ("refresh_token", creds.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ]);
        let body = read(r, "sign-in")
            .map_err(|e| format!("{e} — sign in again with `castwright-engine twitch-login`"))?;
        let token = body["access_token"]
            .as_str()
            .ok_or("Twitch sign-in: no access token in the answer")?
            .to_string();
        if let Some(next) = body["refresh_token"].as_str()
            && next != creds.refresh_token
        {
            keep(&Credentials {
                client_id: creds.client_id.clone(),
                refresh_token: next.to_string(),
            })?;
        }
        let mut api = Self {
            agent,
            endpoints,
            client_id: creds.client_id,
            token,
            broadcaster: String::new(),
            login: String::new(),
            broadcaster_type: String::new(),
            scopes: Vec::new(),
            events: EventAccess::Unknown("not checked yet".into()),
        };
        let me = api.get("users", &[])?;
        api.broadcaster = me["data"][0]["id"]
            .as_str()
            .ok_or("Twitch: the sign-in names no user")?
            .to_string();
        api.login = me["data"][0]["login"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        api.broadcaster_type = me["data"][0]["broadcaster_type"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        api.events = match api.granted_scopes() {
            Ok(granted) => {
                let access = EventAccess::from_granted(&granted);
                api.scopes = granted;
                access
            }
            Err(e) => EventAccess::Unknown(e),
        };
        match &api.events {
            EventAccess::Ready => tracing::info!("Twitch signed in; stream events can be read"),
            EventAccess::Missing(m) => tracing::warn!(
                missing = %m.join(" "),
                "Twitch signed in without the event scopes: stream info works, events need `castwright-engine twitch-login` again"
            ),
            EventAccess::Unknown(why) => {
                tracing::warn!("Twitch signed in; couldn't check its event scopes: {why}")
            }
        }
        Ok(api)
    }

    /// The scopes the current token was granted, from `/oauth2/validate`.
    fn granted_scopes(&self) -> Result<Vec<String>, String> {
        let r = self
            .agent
            .get(format!("{}/validate", self.endpoints.id))
            .header("Authorization", &format!("OAuth {}", self.token))
            .call();
        let v = read(r, "token check")?;
        Ok(v["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Whether this sign-in can read stream events, as checked when it connected.
    pub fn event_access(&self) -> &EventAccess {
        &self.events
    }

    /// The channel signed in as (its login name), as read when connecting.
    pub fn account(&self) -> &str {
        &self.login
    }

    /// The scopes the token was granted, as checked when connecting.
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// The signed-in channel's user id.
    pub fn broadcaster_id(&self) -> &str {
        &self.broadcaster
    }

    /// Whether this sign-in can run polls: `Err` says how to fix it. When the scope check
    /// failed at connect, it's let through, and creating the poll answers.
    pub fn poll_access(&self) -> Result<(), String> {
        if self.scopes.is_empty() || self.scopes.iter().any(|s| s == POLL_SCOPE) {
            Ok(())
        } else {
            Err("Twitch needs re-authorizing for polls: sign in to Twitch again".into())
        }
    }

    /// Whether this sign-in has both ad scopes (#870): `Err` says which are missing and how to
    /// fix it. When the scope check failed at connect, it's let through, and Twitch answers.
    pub fn ad_access(&self) -> Result<(), String> {
        let missing: Vec<&str> = AD_SCOPES
            .iter()
            .copied()
            .filter(|a| !self.scopes.iter().any(|s| s == a))
            .collect();
        if self.scopes.is_empty() || missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Twitch ad breaks need {}: sign in to Twitch again (`castwright-engine twitch-login`)",
                missing.join(" and ")
            ))
        }
    }

    /// `GET /helix/channels/ads` (#870): the channel's ad schedule.
    pub fn ad_schedule(&self) -> Result<castwright_core::ads::AdSchedule, AdCallError> {
        let r = self
            .agent
            .get(format!(
                "{}/channels/ads?broadcaster_id={}",
                self.endpoints.helix,
                enc(&self.broadcaster)
            ))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .call();
        let v = read_ad(r, "ad schedule")?;
        castwright_core::ads::AdSchedule::from_helix(&v).map_err(AdCallError::Other)
    }

    /// `POST /helix/channels/ads/schedule/snooze` (#870): pushes the next scheduled break
    /// back. Twitch says 400 when nothing's scheduled or the channel isn't live, 429 when no
    /// snooze is left.
    pub fn snooze_ad(&self) -> Result<castwright_core::ads::Snoozed, AdCallError> {
        let r = self
            .agent
            .post(format!(
                "{}/channels/ads/schedule/snooze?broadcaster_id={}",
                self.endpoints.helix,
                enc(&self.broadcaster)
            ))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .send_empty();
        let v = read_ad(r, "ad snooze")?;
        castwright_core::ads::Snoozed::from_helix(&v).map_err(AdCallError::Other)
    }

    /// Whether this sign-in can start raids: `Err` says how to fix it. When the scope check
    /// failed at connect, it's let through, and starting the raid answers.
    pub fn raid_access(&self) -> Result<(), String> {
        if self.scopes.is_empty() || self.scopes.iter().any(|s| s == RAID_SCOPE) {
            Ok(())
        } else {
            Err(format!(
                "Twitch raids need `{RAID_SCOPE}`: sign in to Twitch again (`castwright-engine twitch-login`)"
            ))
        }
    }

    /// The user id of channel `login` (`GET /helix/users?login=`). `Err` when Twitch has
    /// no such channel.
    pub fn user_id(&self, login: &str) -> Result<String, String> {
        let v = self.get("users", &[("login", login)])?;
        v["data"][0]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("Twitch has no channel called `{login}`"))
    }

    /// `POST /helix/raids`: raid channel `login` from the signed-in one. Twitch counts down
    /// for a while before the raid goes; this returns once it's accepted.
    pub fn start_raid(&self, login: &str) -> Result<(), String> {
        let to = self.user_id(login)?;
        if to == self.broadcaster {
            return Err("a channel can't raid itself".into());
        }
        let r = self
            .agent
            .post(format!(
                "{}/raids?from_broadcaster_id={}&to_broadcaster_id={}",
                self.endpoints.helix,
                enc(&self.broadcaster),
                enc(&to)
            ))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .send_empty();
        read_status(r, "raid").map(|_| ())
    }

    /// `DELETE /helix/raids`: call off the raid Twitch is counting down.
    pub fn cancel_raid(&self) -> Result<(), String> {
        let r = self
            .agent
            .delete(format!(
                "{}/raids?broadcaster_id={}",
                self.endpoints.helix,
                enc(&self.broadcaster)
            ))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .call();
        read_status(r, "raid cancel").map(|_| ())
    }

    /// Whether this sign-in can make stream markers: `Err` says how to fix it. When the scope
    /// check failed at connect, it's let through, and making the marker answers.
    pub fn marker_access(&self) -> Result<(), String> {
        if self.scopes.is_empty() || self.scopes.iter().any(|s| s == MARKER_SCOPE) {
            Ok(())
        } else {
            Err(format!(
                "Twitch stream markers need `{MARKER_SCOPE}`: sign in to Twitch again (`castwright-engine twitch-login`)"
            ))
        }
    }

    /// `POST /helix/streams/markers`: a marker at this moment of the live stream, with
    /// `description` (at most 140 characters, already checked). Returns Twitch's id and where
    /// it landed in the VOD, in seconds.
    pub fn create_marker(
        &self,
        description: Option<&str>,
    ) -> Result<(String, Option<u64>), String> {
        let mut body = json!({ "user_id": self.broadcaster });
        if let Some(d) = description {
            body["description"] = json!(d);
        }
        let r = self
            .agent
            .post(format!("{}/streams/markers", self.endpoints.helix))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .send_json(&body);
        let v = read_status(r, "stream marker")?;
        let d = &v["data"][0];
        let id = d["id"]
            .as_str()
            .map(str::to_string)
            .or_else(|| d["id"].as_u64().map(|n| n.to_string()))
            .ok_or("Twitch stream marker: the answer had no marker id")?;
        Ok((id, d["position_seconds"].as_u64()))
    }

    /// Whether the channel can run Twitch's own polls: Affiliates and Partners only.
    pub fn native_polls(&self) -> bool {
        !self.broadcaster_type.is_empty()
    }

    /// `POST /helix/polls`: opens a poll, returns its id. The spec is already checked
    /// against Twitch's limits.
    pub fn create_poll(
        &self,
        title: &str,
        choices: &[String],
        duration_s: u32,
    ) -> Result<String, String> {
        let body = json!({
            "broadcaster_id": self.broadcaster,
            "title": title,
            "choices": choices.iter().map(|c| json!({ "title": c })).collect::<Vec<_>>(),
            "duration": duration_s,
        });
        let r = self
            .agent
            .post(format!("{}/polls", self.endpoints.helix))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .send_json(&body);
        let v = read_status(r, "poll")?;
        v["data"][0]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "Twitch poll: the answer had no poll id".into())
    }

    /// `PATCH /helix/polls` with `TERMINATED`: ends poll `id` now and returns its counts, in
    /// choice order. A poll that already ended is `Ok(None)`: its end event has the counts.
    pub fn end_poll(&self, id: &str) -> Result<Option<Vec<u64>>, String> {
        let body = json!({ "broadcaster_id": self.broadcaster, "id": id, "status": "TERMINATED" });
        let r = self
            .agent
            .patch(format!("{}/polls", self.endpoints.helix))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .send_json(&body);
        match read_status(r, "poll end") {
            Ok(v) => Ok(Some(poll_counts(&v["data"][0]))),
            Err(e) if e.contains("HTTP 400") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Creates one EventSub subscription (#217) with this sign-in's token.
    pub fn create_subscription(&self, body: &Value) -> Result<(), String> {
        create_subscription(
            &self.agent,
            &self.endpoints.helix,
            &self.client_id,
            &self.token,
            body,
        )
    }

    /// A Helix read with this sign-in's token, for the counts (#218).
    pub fn helix_get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply, HelixError> {
        helix_get(
            &self.agent,
            &self.endpoints.helix,
            &self.client_id,
            &self.token,
            path,
            query,
        )
    }

    /// The channel signed in as: its login name.
    pub fn login_name(&self) -> Result<String, String> {
        let me = self.get("users", &[("id", &self.broadcaster)])?;
        Ok(me["data"][0]["login"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// What the channel says now.
    pub fn channel(&self) -> Result<ChannelInfo, String> {
        let c = self.get("channels", &[("broadcaster_id", &self.broadcaster)])?;
        let d = &c["data"][0];
        Ok(ChannelInfo {
            title: d["title"].as_str().unwrap_or_default().into(),
            category: d["game_name"].as_str().unwrap_or_default().into(),
            tags: d["tags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(|t| t.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            language: d["broadcaster_language"]
                .as_str()
                .unwrap_or_default()
                .into(),
        })
    }

    /// Change the channel's info, then read it back.
    pub fn update(&self, u: &Update) -> Result<ChannelInfo, String> {
        u.check()?;
        let game_id = match u.category.as_deref() {
            None => None,
            Some("") => Some(String::new()),
            Some(name) => Some(self.category_id(name)?),
        };
        let body = patch_body(u, game_id.as_deref());
        if body.as_object().is_some_and(|b| !b.is_empty()) {
            let r = self
                .agent
                .patch(format!(
                    "{}/channels?broadcaster_id={}",
                    self.endpoints.helix,
                    enc(&self.broadcaster)
                ))
                .header("Authorization", &format!("Bearer {}", self.token))
                .header("Client-Id", &self.client_id)
                .send_json(&body);
            read(r, "channel update")?;
        }
        self.channel()
    }

    /// The id of the category called `name`: an exact match (any case), else Twitch's search
    /// when it finds exactly one.
    fn category_id(&self, name: &str) -> Result<String, String> {
        let g = self.get("games", &[("name", name)])?;
        if let Some(id) = g["data"][0]["id"].as_str() {
            return Ok(id.to_string());
        }
        let s = self.get("search/categories", &[("query", name), ("first", "10")])?;
        let found: Vec<&Value> = s["data"]
            .as_array()
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        if let Some(c) = found.iter().find(|c| {
            c["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        }) {
            return Ok(c["id"].as_str().unwrap_or_default().to_string());
        }
        match found.as_slice() {
            [one] => Ok(one["id"].as_str().unwrap_or_default().to_string()),
            [] => Err(format!("Twitch has no category called `{name}`")),
            many => Err(format!(
                "`{name}` could be any of: {}",
                many.iter()
                    .filter_map(|c| c["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let q: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", enc(v)))
            .collect();
        let url = if q.is_empty() {
            format!("{}/{path}", self.endpoints.helix)
        } else {
            format!("{}/{path}?{}", self.endpoints.helix, q.join("&"))
        };
        let r = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Client-Id", &self.client_id)
            .call();
        read(r, path)
    }
}

/// `POST {helix}/eventsub/subscriptions`. Accepted (202), or already there (409), is fine;
/// anything else comes back as Twitch's own message, with the status so a refused token
/// (401) reads as one. The token is never in the error.
pub fn create_subscription(
    agent: &ureq::Agent,
    helix: &str,
    client_id: &str,
    token: &str,
    body: &Value,
) -> Result<(), String> {
    let r = agent
        .post(format!("{helix}/eventsub/subscriptions"))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Client-Id", client_id)
        .send_json(body);
    let mut resp = r.map_err(|e| format!("Twitch subscription: {e}"))?;
    let status = resp.status().as_u16();
    if status == 202 || status == 409 || (200..300).contains(&status) {
        return Ok(());
    }
    let b: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    Err(format!(
        "Twitch subscription: HTTP {status}: {}",
        api_error(&b, status)
    ))
}

/// A Helix answer, with what the rate-limit headers said.
#[derive(Debug, Clone)]
pub struct Reply {
    pub body: Value,
    /// `Ratelimit-Remaining`: points left in the bucket.
    pub remaining: Option<u64>,
    /// How long until `Ratelimit-Reset` refills the bucket.
    pub reset_in: Option<Duration>,
}

/// Why a Helix read failed.
#[derive(Debug, Clone, PartialEq)]
pub enum HelixError {
    /// 401: the token was refused or lacks a scope. Twitch's own message, never the token.
    Unauthorized(String),
    /// 429: out of points until the bucket refills (`None` when Twitch didn't say when).
    RateLimited(Option<Duration>),
    /// Anything else: the network, Twitch's other errors.
    Other(String),
}

impl std::fmt::Display for HelixError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HelixError::Unauthorized(m) => write!(f, "HTTP 401: {m}"),
            HelixError::RateLimited(_) => write!(f, "HTTP 429: rate limited"),
            HelixError::Other(m) => f.write_str(m),
        }
    }
}

/// Seconds until the epoch second in `Ratelimit-Reset`.
fn reset_in(epoch: u64) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Duration::from_secs(epoch.saturating_sub(now))
}

/// `GET {helix}/{path}?{query}` (#218), with a 401 and a 429 told apart from other errors and
/// the rate-limit headers kept. Shared by the engine and the tests. The token is never in the
/// error.
pub fn helix_get(
    agent: &ureq::Agent,
    helix: &str,
    client_id: &str,
    token: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Reply, HelixError> {
    let q: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect();
    let url = if q.is_empty() {
        format!("{helix}/{path}")
    } else {
        format!("{helix}/{path}?{}", q.join("&"))
    };
    let mut resp = agent
        .get(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Client-Id", client_id)
        .call()
        .map_err(|e| HelixError::Other(format!("Twitch {path}: {e}")))?;
    let header = |name: &str| -> Option<u64> {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
    };
    let remaining = header("ratelimit-remaining");
    let reset = header("ratelimit-reset").map(reset_in);
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    match status {
        200..=299 => Ok(Reply {
            body,
            remaining,
            reset_in: reset,
        }),
        401 => Err(HelixError::Unauthorized(api_error(&body, status))),
        429 => Err(HelixError::RateLimited(reset)),
        _ => Err(HelixError::Other(format!(
            "Twitch {path}: HTTP {status}: {}",
            api_error(&body, status)
        ))),
    }
}

/// An HTTP client for Twitch with the engine's timeouts.
pub fn http_agent() -> ureq::Agent {
    agent()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// A poll's (or a poll event's) vote counts, in choice order.
pub fn poll_counts(poll: &Value) -> Vec<u64> {
    poll["choices"]
        .as_array()
        .map(|c| c.iter().map(|c| c["votes"].as_u64().unwrap_or(0)).collect())
        .unwrap_or_default()
}

/// [`read`], with the HTTP status in the error, so a caller can tell a 400 from a 403.
fn read_status(
    r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<Value, String> {
    let mut resp = r.map_err(|e| format!("Twitch {what}: {e}"))?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        Ok(body)
    } else {
        Err(format!(
            "Twitch {what}: HTTP {status}: {}",
            api_error(&body, status)
        ))
    }
}

/// Why an ad call (#870) failed, with the HTTP status kept apart so the caller can tell a
/// refused token from a missing scope from Twitch saying no.
#[derive(Debug, Clone, PartialEq)]
pub enum AdCallError {
    /// 401 or 403: Twitch's message. A scope message means a missing scope; anything else, a
    /// refused token.
    Unauthorized(String),
    /// 400 (not live, nothing scheduled) or 429 (no snoozes left, or another request running).
    Refused(String),
    /// The network, a bad answer, Twitch's other errors.
    Other(String),
}

impl AdCallError {
    /// Whether it says the sign-in lacks a scope.
    pub fn missing_scope(&self) -> bool {
        matches!(self, Self::Unauthorized(m) if m.to_lowercase().contains("scope"))
    }
}

impl std::fmt::Display for AdCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(m) | Self::Refused(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

fn read_ad(
    r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<Value, AdCallError> {
    let mut resp = r.map_err(|e| AdCallError::Other(format!("Twitch {what}: {e}")))?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    let message = || format!("Twitch {what}: HTTP {status}: {}", api_error(&body, status));
    match status {
        200..=299 => Ok(body),
        401 | 403 => Err(AdCallError::Unauthorized(message())),
        400 | 429 => Err(AdCallError::Refused(message())),
        _ => Err(AdCallError::Other(message())),
    }
}

/// A response body as JSON (an empty body as `null`), or Twitch's own error message.
fn read(
    r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<Value, String> {
    let mut resp = r.map_err(|e| format!("Twitch {what}: {e}"))?;
    let status = resp.status();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!(
            "Twitch {what}: {}",
            api_error(&body, status.as_u16())
        ))
    }
}

fn api_error(body: &Value, status: u16) -> String {
    body["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

fn load() -> Result<Credentials, String> {
    let raw = crate::secrets::load_sign_in(KEYRING_ACCOUNT)?.ok_or_else(|| {
        "not signed in to Twitch — run `castwright-engine twitch-login <client-id>`".to_string()
    })?;
    serde_json::from_str(&raw).map_err(|_| {
        "the stored Twitch sign-in is unreadable — run `castwright-engine twitch-login`".into()
    })
}

/// The stored sign-in's client id, for signing in again without retyping it.
pub fn stored_client_id() -> Option<String> {
    load().ok().map(|c| c.client_id)
}

// ---------- sign-in ----------

/// What to show whoever approves the sign-in.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    device_code: String,
    interval: Duration,
    expires: Instant,
}

impl DeviceCode {
    /// How long the code has left.
    pub fn expires_in(&self) -> Duration {
        self.expires.saturating_duration_since(Instant::now())
    }
}

/// How a device-code sign-in ended without a sign-in.
#[derive(Debug, Clone, PartialEq)]
pub enum LoginEnd {
    /// Nobody approved the code in time.
    Expired,
    /// Whoever opened the code declined it.
    Denied,
    /// [`poll_login`]'s `cancel` was set.
    Cancelled,
    /// Twitch or the network said something else. Never holds a token.
    Failed(String),
}

impl std::fmt::Display for LoginEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoginEnd::Expired => {
                f.write_str("the code expired before it was approved — run the sign-in again")
            }
            LoginEnd::Denied => f.write_str("the sign-in was declined on Twitch"),
            LoginEnd::Cancelled => f.write_str("the sign-in was cancelled"),
            LoginEnd::Failed(e) => f.write_str(e),
        }
    }
}

/// Start a device-code sign-in for `client_id`.
pub fn start_login(endpoints: &Endpoints, client_id: &str) -> Result<DeviceCode, String> {
    let r = agent()
        .post(format!("{}/device", endpoints.id))
        .send_form([("client_id", client_id), ("scopes", scope_param().as_str())]);
    let b = read(r, "sign-in")?;
    let field = |k: &str| {
        b[k].as_str()
            .map(String::from)
            .ok_or_else(|| format!("Twitch sign-in: no `{k}` in the answer"))
    };
    Ok(DeviceCode {
        user_code: field("user_code")?,
        verification_uri: field("verification_uri")?,
        device_code: field("device_code")?,
        interval: Duration::from_secs(b["interval"].as_u64().unwrap_or(5).max(1)),
        expires: Instant::now() + Duration::from_secs(b["expires_in"].as_u64().unwrap_or(1800)),
    })
}

/// Wait for the code to be approved, then return the sign-in to keep.
pub fn finish_login(
    endpoints: &Endpoints,
    client_id: &str,
    code: &DeviceCode,
) -> Result<Credentials, String> {
    let never = std::sync::atomic::AtomicBool::new(false);
    poll_login(endpoints, client_id, code, &never).map_err(|e| e.to_string())
}

/// [`finish_login`] that stops soon after `cancel` is set, and says how it ended.
pub fn poll_login(
    endpoints: &Endpoints,
    client_id: &str,
    code: &DeviceCode,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Credentials, LoginEnd> {
    use std::sync::atomic::Ordering;
    let agent = agent();
    let mut wait = code.interval;
    loop {
        // Sleep in short steps, so a cancel doesn't wait out the interval.
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if cancel.load(Ordering::SeqCst) {
                return Err(LoginEnd::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(LoginEnd::Cancelled);
        }
        if Instant::now() >= code.expires {
            return Err(LoginEnd::Expired);
        }
        let scopes = scope_param();
        let r = agent.post(format!("{}/token", endpoints.id)).send_form([
            ("client_id", client_id),
            ("scopes", scopes.as_str()),
            ("device_code", code.device_code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ]);
        match read(r, "sign-in") {
            Ok(b) => {
                let refresh_token = b["refresh_token"].as_str().ok_or_else(|| {
                    LoginEnd::Failed("Twitch sign-in: no refresh token in the answer".into())
                })?;
                return Ok(Credentials {
                    client_id: client_id.to_string(),
                    refresh_token: refresh_token.to_string(),
                });
            }
            Err(e) if e.contains("authorization_pending") => {}
            Err(e) if e.contains("slow_down") => wait += Duration::from_secs(5),
            Err(e) if e.contains("access_denied") => return Err(LoginEnd::Denied),
            // Twitch's answer for a code that has run out.
            Err(e) if e.contains("expired_token") || e.contains("invalid device code") => {
                return Err(LoginEnd::Expired);
            }
            Err(e) => return Err(LoginEnd::Failed(e)),
        }
    }
}

/// `castwright-engine twitch-login`: sign in once and keep the result in the keyring.
pub fn login(client_id: &str) -> Result<(), String> {
    let endpoints = Endpoints::default();
    let code = start_login(&endpoints, client_id)?;
    eprintln!(
        "On a device signed in to the channel's Twitch account, open {} and enter {}",
        code.verification_uri, code.user_code
    );
    eprintln!("Waiting for it to be approved…");
    let creds = finish_login(&endpoints, client_id, &code)?;
    crate::secrets::store_sign_in(
        KEYRING_ACCOUNT,
        &serde_json::to_string(&creds).map_err(|e| e.to_string())?,
    )
}

/// Percent-encode a query value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    #[test]
    fn updates_are_checked_against_twitchs_rules() {
        let ok = Update {
            title: Some("Fixing a G11 PSU".into()),
            tags: Some(vec!["Repair".into(), "Electronics".into()]),
            language: Some("en".into()),
            ..Default::default()
        };
        assert!(ok.check().is_ok());
        let bad = |u: Update| u.check().unwrap_err();
        assert!(
            bad(Update {
                title: Some(" ".into()),
                ..Default::default()
            })
            .contains("empty")
        );
        assert!(
            bad(Update {
                title: Some("x".repeat(141)),
                ..Default::default()
            })
            .contains("140")
        );
        assert!(
            bad(Update {
                tags: Some(vec!["Board Repair".into()]),
                ..Default::default()
            })
            .contains("no spaces")
        );
        assert!(
            bad(Update {
                tags: Some((0..11).map(|i| format!("t{i}")).collect()),
                ..Default::default()
            })
            .contains("at most 10")
        );
        assert!(
            bad(Update {
                language: Some("english".into()),
                ..Default::default()
            })
            .contains("two-letter")
        );
    }

    #[test]
    fn the_patch_carries_only_what_changes() {
        let u = Update {
            title: Some("t".into()),
            ..Default::default()
        };
        assert_eq!(patch_body(&u, None), json!({"title": "t"}));
        let u = Update {
            category: Some(String::new()),
            tags: Some(vec![]),
            language: Some("en".into()),
            ..Default::default()
        };
        assert_eq!(
            patch_body(&u, Some("")),
            json!({"game_id": "", "tags": [], "broadcaster_language": "en"})
        );
        assert!(
            serde_json::from_value::<Update>(json!({"titel": "x"})).is_err(),
            "a misspelt field is refused, not ignored"
        );
    }

    /// A stand-in for Twitch: answers each request by method and path, records them.
    fn fake(answer: fn(&str, &str, &str) -> (u16, String)) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let mut c = conn.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    match c.read(&mut buf) {
                        Ok(0) | Err(_) => break req.len(),
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                };
                let head = String::from_utf8_lossy(&req[..head_end]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                while req.len() < head_end + len {
                    match c.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&req[head_end..]).to_string();
                let mut first = head.lines().next().unwrap_or_default().split(' ');
                let (method, path) = (
                    first.next().unwrap_or_default(),
                    first.next().unwrap_or_default(),
                );
                log.lock().unwrap().push(format!("{method} {path} {body}"));
                let (status, out) = answer(method, path, &body);
                let _ = write!(
                    c,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        (base, seen)
    }

    fn endpoints(base: &str) -> Endpoints {
        Endpoints {
            id: format!("{base}/oauth2"),
            helix: format!("{base}/helix"),
        }
    }

    fn twitch(method: &str, path: &str, body: &str) -> (u16, String) {
        let ok = |v: Value| (200, v.to_string());
        match (method, path.split('?').next().unwrap_or_default()) {
            ("POST", "/oauth2/token") if body.contains("grant_type=refresh_token") => {
                ok(json!({"access_token": "at", "refresh_token": "r2"}))
            }
            ("GET", "/helix/users") => ok(json!({"data": [{"id": "42", "login": "yolorepair"}]})),
            ("GET", "/helix/channels") => ok(json!({"data": [{
                "broadcaster_id": "42", "title": "Old title", "game_name": "Just Chatting",
                "tags": ["Repair"], "broadcaster_language": "en"}]})),
            ("GET", "/helix/games") if path.contains("name=Science%20%26%20Technology") => {
                ok(json!({"data": [{"id": "509670", "name": "Science & Technology"}]}))
            }
            ("GET", "/helix/games") => ok(json!({"data": []})),
            ("GET", "/helix/search/categories") if path.contains("query=science") => {
                ok(json!({"data": [
                {"id": "509670", "name": "Science & Technology"},
                {"id": "1", "name": "Science Fiction"}]}))
            }
            ("GET", "/helix/search/categories") => ok(json!({"data": []})),
            ("PATCH", "/helix/channels") => (204, String::new()),
            _ => (404, json!({"message": "not here"}).to_string()),
        }
    }

    /// Twitch with a sign-in from before the event scopes.
    fn old_sign_in(method: &str, path: &str, body: &str) -> (u16, String) {
        match (method, path) {
            ("POST", "/oauth2/token") => (
                200,
                json!({"access_token": "ACCESS-0123456789", "refresh_token": "REFRESH-9876543210"})
                    .to_string(),
            ),
            ("GET", "/oauth2/validate") => (
                200,
                json!({"client_id": "cid", "login": "yolorepair", "user_id": "42",
                       "scopes": [STREAM_INFO_SCOPE], "expires_in": 14000})
                .to_string(),
            ),
            _ => twitch(method, path, body),
        }
    }

    /// Twitch with a sign-in that has every scope.
    fn full_sign_in(method: &str, path: &str, body: &str) -> (u16, String) {
        match (method, path) {
            ("GET", "/oauth2/validate") => {
                let mut scopes = vec![STREAM_INFO_SCOPE];
                scopes.extend(EVENT_SCOPES);
                (
                    200,
                    json!({"client_id": "cid", "login": "yolorepair", "user_id": "42",
                           "scopes": scopes, "expires_in": 14000})
                    .to_string(),
                )
            }
            _ => old_sign_in(method, path, body),
        }
    }

    /// Connects against `answer` with a log subscriber on, returning the API and the log.
    fn connect_logged(answer: fn(&str, &str, &str) -> (u16, String)) -> (Api, String) {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let (base, _) = fake(answer);
        let api = tracing::subscriber::with_default(sub, || {
            Api::connect_with(
                endpoints(&base),
                Credentials {
                    client_id: "cid".into(),
                    refresh_token: "REFRESH-OLD-5555".into(),
                },
                |_| Ok(()),
            )
            .unwrap()
        });
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (api, log)
    }

    fn assert_no_tokens(log: &str) {
        for secret in [
            "ACCESS-0123456789",
            "REFRESH-9876543210",
            "REFRESH-OLD-5555",
        ] {
            assert!(!log.contains(secret), "a token reached the log: {log}");
        }
    }

    #[test]
    fn an_old_sign_in_keeps_stream_info_and_says_which_event_scopes_are_missing() {
        let (api, log) = connect_logged(old_sign_in);
        assert_eq!(
            api.channel().unwrap().title,
            "Old title",
            "stream info still works"
        );
        let EventAccess::Missing(missing) = api.event_access() else {
            panic!("{:?}", api.event_access())
        };
        assert_eq!(missing.as_slice(), EVENT_SCOPES);
        let msg = api.event_access().problem().unwrap();
        assert!(
            msg.contains("twitch-login") && msg.contains("bits:read"),
            "{msg}"
        );
        let status = api.event_access().to_json();
        assert_eq!(status["events"], "sign_in_again");
        assert_eq!(
            status["missing_scopes"].as_array().unwrap().len(),
            EVENT_SCOPES.len()
        );
        assert!(log.contains("without the event scopes"), "{log}");
        assert_no_tokens(&log);
    }

    #[test]
    fn a_full_sign_in_can_read_events() {
        let (api, log) = connect_logged(full_sign_in);
        assert_eq!(api.event_access(), &EventAccess::Ready);
        assert_eq!(api.event_access().problem(), None);
        assert_eq!(api.event_access().to_json(), json!({"events": "ready"}));
        assert!(log.contains("stream events can be read"), "{log}");
        assert_no_tokens(&log);
    }

    #[test]
    fn a_failed_scope_check_is_unknown_not_fatal() {
        // The plain fake has no /oauth2/validate.
        let (api, log) = connect_logged(twitch);
        assert!(
            matches!(api.event_access(), EventAccess::Unknown(_)),
            "{:?}",
            api.event_access()
        );
        assert_eq!(api.event_access().to_json()["events"], "unknown");
        assert!(api.channel().is_ok());
        assert_no_tokens(&log);
    }

    #[test]
    fn the_sign_in_asks_for_every_scope() {
        let p = scope_param();
        assert!(p.starts_with("channel:manage:broadcast "));
        for s in EVENT_SCOPES {
            assert!(p.split(' ').any(|x| x == *s), "{s}");
        }
        assert!(
            p.split(' ').any(|x| x == POLL_SCOPE),
            "polls ask for their own scope: {p}"
        );
        for s in AD_SCOPES {
            assert!(p.split(' ').any(|x| x == *s), "ads ask for {s}: {p}");
            assert!(!EVENT_SCOPES.contains(s), "events don't need {s}");
        }
        assert!(
            p.split(' ').any(|x| x == RAID_SCOPE),
            "raids ask for their own scope: {p}"
        );
        assert_eq!(
            p.matches("manage:").count(),
            4,
            "only stream info, polls, snoozing ads and raids write: {p}"
        );
        assert!(!EVENT_SCOPES.contains(&POLL_SCOPE), "events don't need it");
        assert!(!EVENT_SCOPES.contains(&RAID_SCOPE), "events don't need it");
    }

    /// Twitch for raids (#878): a sign-in with the raid scope, one channel to raid.
    fn raid_sign_in(method: &str, path: &str, body: &str) -> (u16, String) {
        match (method, path) {
            ("GET", "/oauth2/validate") => (
                200,
                json!({"client_id": "cid", "login": "yolorepair", "user_id": "42",
                       "scopes": [STREAM_INFO_SCOPE, RAID_SCOPE], "expires_in": 14000})
                .to_string(),
            ),
            ("GET", "/helix/users?login=pal") => (
                200,
                json!({"data": [{"id": "77", "login": "pal"}]}).to_string(),
            ),
            ("GET", p) if p.starts_with("/helix/users?login=") => {
                (200, json!({"data": []}).to_string())
            }
            ("POST", "/helix/raids?from_broadcaster_id=42&to_broadcaster_id=77") => (
                200,
                json!({"data": [{"created_at": "2026-12-28T22:00:00Z", "is_mature": false}]})
                    .to_string(),
            ),
            ("DELETE", "/helix/raids?broadcaster_id=42") => (204, String::new()),
            _ => twitch(method, path, body),
        }
    }

    #[test]
    fn a_pending_raid_is_called_off_by_broadcaster() {
        let (base, seen) = fake(raid_sign_in);
        let (api, _) = connected(&base);
        api.cancel_raid().unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("DELETE /helix/raids?broadcaster_id=42 "))
        );
        // None pending (it went already): Twitch's own words come back.
        let (base, _) = fake(|m, p, b| match m {
            "DELETE" => (404, json!({"message": "no pending raid"}).to_string()),
            _ => raid_sign_in(m, p, b),
        });
        let (api, _) = connected(&base);
        let e = api.cancel_raid().unwrap_err();
        assert!(e.contains("404") && e.contains("no pending raid"), "{e}");
    }

    #[test]
    fn a_raid_resolves_the_login_then_starts_it() {
        let (base, seen) = fake(raid_sign_in);
        let (api, _) = connected(&base);
        assert_eq!(api.raid_access(), Ok(()));
        api.start_raid("pal").unwrap();
        let seen = seen.lock().unwrap();
        let users = seen
            .iter()
            .position(|r| r.starts_with("GET /helix/users?login=pal "))
            .expect("looked up the login");
        let raid = seen
            .iter()
            .position(|r| {
                r.starts_with("POST /helix/raids?from_broadcaster_id=42&to_broadcaster_id=77 ")
            })
            .expect("started the raid");
        assert!(users < raid);
    }

    #[test]
    fn a_raid_to_an_unknown_login_says_so_and_never_posts() {
        let (base, seen) = fake(raid_sign_in);
        let (api, _) = connected(&base);
        let e = api.start_raid("nobody").unwrap_err();
        assert!(e.contains("no channel called `nobody`"), "{e}");
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("POST /helix/raids"))
        );
    }

    #[test]
    fn a_sign_in_without_the_raid_scope_is_told_to_sign_in_again() {
        // The full sign-in has stream info and events, but no raids.
        let (base, _) = fake(full_sign_in);
        let (api, _) = connected(&base);
        let e = api.raid_access().unwrap_err();
        assert!(e.contains(RAID_SCOPE) && e.contains("twitch-login"), "{e}");
        // An unchecked sign-in is let through, and Twitch's own answer counts.
        let (base, _) = fake(|m, p, b| match (m, p) {
            ("POST", p) if p.starts_with("/helix/raids") => (
                401,
                json!({"message": "Missing scope: channel:manage:raids"}).to_string(),
            ),
            _ => raid_sign_in(m, p, b),
        });
        let (api, _) = connected(&base);
        let e = api.start_raid("pal").unwrap_err();
        assert!(e.contains("HTTP 401") && e.contains("Missing scope"), "{e}");
    }

    #[test]
    fn a_channel_cant_raid_itself() {
        let (base, _) = fake(|m, p, b| match (m, p) {
            ("GET", "/helix/users?login=yolorepair") => (
                200,
                json!({"data": [{"id": "42", "login": "yolorepair"}]}).to_string(),
            ),
            _ => raid_sign_in(m, p, b),
        });
        let (api, _) = connected(&base);
        assert!(api.start_raid("yolorepair").unwrap_err().contains("itself"));
    }

    fn connected(base: &str) -> (Api, Option<Credentials>) {
        let mut kept = None;
        let api = Api::connect_with(
            endpoints(base),
            Credentials {
                client_id: "cid".into(),
                refresh_token: "r1".into(),
            },
            |c| {
                kept = Some(c.clone());
                Ok(())
            },
        )
        .unwrap();
        (api, kept)
    }

    #[test]
    fn connecting_keeps_the_rotated_refresh_token_and_reads_the_channel() {
        let (base, seen) = fake(twitch);
        let (api, kept) = connected(&base);
        assert_eq!(
            kept.unwrap().refresh_token,
            "r2",
            "a public client's token works once"
        );
        assert_eq!(api.login_name().unwrap(), "yolorepair");
        assert_eq!(
            api.channel().unwrap(),
            ChannelInfo {
                title: "Old title".into(),
                category: "Just Chatting".into(),
                tags: vec!["Repair".into()],
                language: "en".into(),
            }
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|r| r.starts_with("GET /helix/channels?broadcaster_id=42"))
        );
    }

    #[test]
    fn an_update_looks_up_the_category_and_patches_only_whats_given() {
        let (base, seen) = fake(twitch);
        let (api, _) = connected(&base);
        api.update(&Update {
            title: Some("Fixing a G11 PSU".into()),
            category: Some("Science & Technology".into()),
            ..Default::default()
        })
        .unwrap();
        let patch = seen
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.starts_with("PATCH "))
            .cloned()
            .unwrap();
        assert!(
            patch.starts_with("PATCH /helix/channels?broadcaster_id=42 "),
            "{patch}"
        );
        let body: Value = serde_json::from_str(patch.splitn(3, ' ').nth(2).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"title": "Fixing a G11 PSU", "game_id": "509670"})
        );
    }

    #[test]
    fn a_loose_category_name_is_found_or_explained() {
        let (base, _) = fake(twitch);
        let (api, _) = connected(&base);
        let e = api.category_id("science").unwrap_err();
        assert!(
            e.contains("Science & Technology") && e.contains("Science Fiction"),
            "{e}"
        );
        assert!(
            api.category_id("nope")
                .unwrap_err()
                .contains("no category called `nope`")
        );
        assert_eq!(api.category_id("Science & Technology").unwrap(), "509670");
    }

    #[test]
    fn a_refused_sign_in_says_to_sign_in_again() {
        let (base, _) =
            fake(|_, _, _| (400, json!({"message": "Invalid refresh token"}).to_string()));
        let e = Api::connect_with(
            endpoints(&base),
            Credentials {
                client_id: "cid".into(),
                refresh_token: "r1".into(),
            },
            |_| Ok(()),
        )
        .err()
        .unwrap();
        assert!(
            e.contains("Invalid refresh token") && e.contains("twitch-login"),
            "{e}"
        );
    }

    #[test]
    fn the_device_flow_waits_for_approval() {
        static POLLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let (base, seen) = fake(|_, path, _| match path {
            "/oauth2/device" => (
                200,
                json!({"device_code": "dc", "user_code": "ABCD-EFGH",
                       "verification_uri": "https://www.twitch.tv/activate",
                       "interval": 1, "expires_in": 60})
                .to_string(),
            ),
            "/oauth2/token" if POLLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => (
                400,
                json!({"status": 400, "message": "authorization_pending"}).to_string(),
            ),
            "/oauth2/token" => (
                200,
                json!({"access_token": "at", "refresh_token": "rt", "scope": [STREAM_INFO_SCOPE]})
                    .to_string(),
            ),
            _ => (404, String::new()),
        });
        let ep = endpoints(&base);
        let code = start_login(&ep, "cid").unwrap();
        assert_eq!(code.user_code, "ABCD-EFGH");
        let creds = finish_login(&ep, "cid", &code).unwrap();
        assert_eq!(creds.refresh_token, "rt");
        assert_eq!(POLLS.load(std::sync::atomic::Ordering::SeqCst), 2);
        let seen = seen.lock().unwrap();
        let device = seen
            .iter()
            .find(|r| r.starts_with("POST /oauth2/device"))
            .unwrap();
        assert!(
            device.contains("bits%3Aread") && device.contains("channel%3Amanage%3Abroadcast"),
            "{device}"
        );
    }
}

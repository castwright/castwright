// SPDX-License-Identifier: AGPL-3.0-or-later
//! YouTube broadcasts (castwright/castwright#98). YouTube only shows a stream key's video when
//! a broadcast is bound to that key, and a scheduled broadcast is single-use: once it ends,
//! the key goes nowhere until someone schedules another in Studio. So before going live,
//! Castwright finds the broadcast bound to the destination's key — the one already live, or
//! the next scheduled one — or creates and binds a new one. The YouTube output's push waits for
//! that bind ([`HeldPush`]), because auto-start only fires when video arrives on a stream that
//! already has a broadcast bound (#523). Once the video arrives it puts the broadcast on air
//! itself if auto-start didn't.
//!
//! Signing in, two ways. Both keep the client id, secret and refresh token together in the
//! keyring as `castwright/youtube-oauth`; the token is never written to the config.
//!
//! - `castwright-engine youtube-login`: an installed-app OAuth flow with PKCE on a loopback
//!   port, with a Google Cloud "Desktop app" client. It only works on the engine's machine.
//! - `accounts.sign-in {platform: "youtube"}` from the desk (#272): Google's device flow for
//!   "TVs and Limited Input devices" ([`start_device_login`], [`poll_device_login`]). It needs
//!   its own client of that type, kept apart from the desktop one ([`device_client`]).
//!
//! Everything here blocks; it runs on the go-live path, which is already off the async workers.

use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API: &str = "https://www.googleapis.com/youtube/v3";
/// `liveChatMessages.streamList`: a server-streaming call on its own host.
const STREAM_API: &str = "https://youtube.googleapis.com/youtube/v3";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
/// Manage broadcasts and streams. (`youtube.force-ssl` would do too; there's nothing narrower.)
const SCOPE: &str = "https://www.googleapis.com/auth/youtube";
/// What the device flow asks for: managing broadcasts, and reading the channel. Both are on
/// Google's list for limited-input clients.
pub const DEVICE_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/youtube",
    "https://www.googleapis.com/auth/youtube.readonly",
];
const DEVICE_URL: &str = "https://oauth2.googleapis.com/device/code";
/// Where the sign-in lives in the keyring.
pub const KEYRING_ACCOUNT: &str = "youtube-oauth";
/// Where the "TVs and Limited Input devices" client lives in the keyring, apart from the
/// sign-in: `<sign-in service>/youtube-device-client` (`castwright` unless
/// `CASTWRIGHT_KEYRING_SERVICE` says otherwise), `{client_id, client_secret}`.
pub const DEVICE_CLIENT_ACCOUNT: &str = "youtube-device-client";

/// The sign-in kept in the keyring.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    /// Made with the limited-input client (the device flow), whose client `youtube-login`
    /// can't reuse.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub device: bool,
}

impl Credentials {
    /// Which sign-in this is, as a number to compare: the client and its refresh token,
    /// hashed. Never shown or written anywhere; it only tells two sign-ins apart (#555).
    pub fn identity(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (&self.client_id, &self.refresh_token).hash(&mut h);
        h.finish()
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("client_id", &self.client_id)
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

/// An OAuth client: the limited-input one, for the device flow.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Client {
    pub client_id: String,
    pub client_secret: String,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

/// Where Google answers. Tests point these at a local stand-in.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// The device flow's code endpoint.
    pub device: String,
    /// The token endpoint: the device flow's polls and every refresh.
    pub token: String,
    /// The Data API.
    pub api: String,
    /// Where `streamList` answers.
    pub stream: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            device: DEVICE_URL.into(),
            token: TOKEN_URL.into(),
            api: API.into(),
            stream: STREAM_API.into(),
        }
    }
}

/// The broadcast a go-live uses.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Broadcast {
    pub id: String,
    pub title: String,
    /// The `liveStream` it's bound to (the destination's key): for a broadcast that was
    /// already there, its own `contentDetails.boundStreamId`, which [`pick_bound`] only takes
    /// when it is the key's stream. Every status read goes to this id.
    #[serde(skip)]
    pub stream_id: String,
    /// `created` (made by Castwright for this go-live), `scheduled` or `live`.
    pub source: &'static str,
    /// The broadcast ends when the stream stops (set in Studio). A short test stop then uses
    /// the broadcast up.
    pub auto_stop: bool,
    /// The broadcast has a monitor stream, so YouTube wants `ready → testing → live`; without
    /// one it's `ready → live` (`liveBroadcasts.transition`).
    #[serde(skip)]
    pub monitor: bool,
    /// `public`, `unlisted` or `private`, as YouTube has it (empty when it didn't say).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub privacy: String,
    /// YouTube's `latencyPreference`: `normal`, `low` or `ultraLow` (empty when it didn't say).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub latency: String,
}

impl Broadcast {
    /// What's worth a warning about a broadcast set up in Studio that a go-live reuses (#555):
    /// it isn't public, or it doesn't play at the configured latency. A broadcast Castwright
    /// made has the config's settings, so it never gets one.
    pub fn reuse_warnings(&self, want: castwright_core::model::YouTubeLatency) -> Vec<String> {
        let mut out = Vec::new();
        if self.source == "created" {
            return out;
        }
        if matches!(self.privacy.as_str(), "unlisted" | "private") {
            out.push(format!(
                "the YouTube broadcast it reuses, \"{}\" ({}), is {}: only people with the link{} can watch. Change it in Studio, or set `privacy` with stream info",
                self.title,
                self.id,
                self.privacy,
                if self.privacy == "private" { " and access" } else { "" },
            ));
        }
        if !self.latency.is_empty() && self.latency != want.api_value() {
            out.push(format!(
                "the YouTube broadcast it reuses, \"{}\" ({}), plays at {} latency, not the configured {}. Studio's setting wins for a broadcast set up there",
                self.title,
                self.id,
                latency_name(&self.latency),
                latency_name(want.api_value()),
            ));
        }
        out
    }
}

/// `ultraLow` → `ultra-low`, the config's spelling.
fn latency_name(api: &str) -> &str {
    match api {
        "ultraLow" => "ultra-low",
        other => other,
    }
}

/// What to use for a broadcast Castwright creates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Template {
    pub title: Option<String>,
    pub description: Option<String>,
    pub privacy: Option<String>,
    /// How far behind live it plays (#536). Only a created broadcast gets it: one that was
    /// scheduled or made in Studio keeps its own.
    pub latency: castwright_core::model::YouTubeLatency,
}

pub struct Api {
    agent: ureq::Agent,
    /// The access token, renewed before it lapses and after a refusal (#528).
    auth: Auth,
    /// What the token was granted, from the refresh's answer (empty when it didn't say).
    scopes: Vec<String>,
    /// Where the Data API answers; tests point it at a local server.
    base: String,
    /// Where `streamList` answers.
    stream_base: String,
    /// Every call is counted here, so the live chat reader knows what's left of the day.
    ledger: Option<std::sync::Arc<crate::youtube_chat::Ledger>>,
}

impl Api {
    /// Sign in with the stored credentials.
    pub fn connect() -> Result<Self, String> {
        Self::connect_with(&Endpoints::default(), &load()?)
    }

    /// Sign in with `creds` against `endpoints`.
    pub fn connect_with(endpoints: &Endpoints, creds: &Credentials) -> Result<Self, String> {
        let agent = agent();
        let fresh = refresh(&agent, &endpoints.token, creds)?;
        let renew_at = Some(fresh.renew_at());
        Ok(Self {
            agent,
            auth: Auth {
                renew: Some((endpoints.token.clone(), creds.clone())),
                now: std::sync::Mutex::new(Token {
                    access: fresh.access,
                    renew_at,
                }),
            },
            scopes: fresh.scopes,
            base: endpoints.api.clone(),
            stream_base: endpoints.stream.clone(),
            ledger: crate::youtube_chat::shared_ledger(),
        })
    }

    /// The scopes the token was granted, as Google said when signing in.
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// An API at `base` (both hosts) with an access token already in hand, counting into
    /// `ledger`. It never renews the token. For tests against a local stand-in.
    pub fn at(
        base: &str,
        token: &str,
        ledger: Option<std::sync::Arc<crate::youtube_chat::Ledger>>,
    ) -> Self {
        Self {
            agent: agent(),
            auth: Auth {
                renew: None,
                now: std::sync::Mutex::new(Token {
                    access: token.into(),
                    renew_at: None,
                }),
            },
            scopes: Vec::new(),
            base: base.into(),
            stream_base: base.into(),
            ledger,
        }
    }

    /// Count a call against the day's quota.
    fn charge(&self, method: &str, path: &str) {
        if let Some(l) = &self.ledger {
            l.charge(crate::youtube_chat::cost(method, path));
        }
    }

    /// The access token to send now, renewed first when it's near its end. Callers wait while
    /// one of them renews, so a lapse costs one refresh however many threads share the `Api`.
    fn access(&self) -> String {
        let mut t = self.auth.now.lock().unwrap_or_else(|e| e.into_inner());
        if t.renew_at.is_some_and(|at| std::time::Instant::now() >= at) {
            self.renew(&mut t, "near its end");
        }
        t.access.clone()
    }

    /// Get a new access token into `t`. A failed renewal keeps the old token (it may still
    /// have a few minutes) and tries again on a call after [`RENEW_RETRY`].
    fn renew(&self, t: &mut Token, why: &str) -> bool {
        let Some((url, creds)) = &self.auth.renew else {
            return false;
        };
        // Signing in again isn't a Data API call: nothing is charged.
        match refresh(&self.agent, url, creds) {
            Ok(fresh) => {
                t.renew_at = Some(fresh.renew_at());
                t.access = fresh.access;
                tracing::debug!(why, "youtube: access token renewed");
                true
            }
            Err(e) => {
                t.renew_at = Some(std::time::Instant::now() + RENEW_RETRY);
                tracing::warn!("youtube: couldn't renew the access token: {e}");
                false
            }
        }
    }

    /// `call` with the access token; if YouTube refuses it (401), renew the token once and
    /// call once more. A token another caller already replaced isn't renewed again.
    fn send(
        &self,
        call: impl Fn(&str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        let used = self.access();
        let resp = call(&format!("Bearer {used}"))?;
        if resp.status().as_u16() != 401 {
            return Ok(resp);
        }
        let retry = {
            let mut t = self.auth.now.lock().unwrap_or_else(|e| e.into_inner());
            (t.access != used || self.renew(&mut t, "refused")).then(|| t.access.clone())
        };
        match retry {
            Some(access) => {
                drop(resp);
                call(&format!("Bearer {access}"))
            }
            None => Ok(resp),
        }
    }

    /// `call` with the access token, renewed once after a 401: [`Self::send`] for the
    /// recording uploads (#858), which bring their own agent and count their own quota.
    pub(crate) fn authorized(
        &self,
        call: impl Fn(&str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        self.send(call)
    }

    /// Whether spending `units` more keeps the day under the 90 % cut, so the next stream's
    /// go-live, chat reading and ending still have quota (always, without a ledger).
    pub(crate) fn quota_allows(&self, units: u64) -> bool {
        self.ledger.as_ref().is_none_or(|l| l.allows(units))
    }

    /// Count `units` spent against the day's quota.
    pub(crate) fn charge_units(&self, units: u64) {
        if let Some(l) = &self.ledger {
            l.charge(units);
        }
    }

    /// The live chat of broadcast `id`, if it has one (a broadcast's chat opens when it's
    /// scheduled, and goes once it ends).
    pub fn live_chat_id(&self, id: &str) -> Result<Option<String>, String> {
        let l = self.get("liveBroadcasts", &[("part", "snippet"), ("id", id)])?;
        if l["items"][0].is_null() {
            return Err(format!("broadcast {id} not found"));
        }
        Ok(l["items"][0]["snippet"]["liveChatId"]
            .as_str()
            .map(str::to_string))
    }

    /// One `liveChatMessages.streamList` open: hands each JSON object the server pushes to
    /// `each` as it arrives, until the server closes the stream. Billed per open.
    pub fn stream_chat(
        &self,
        chat: &str,
        page: Option<&str>,
        each: &mut dyn FnMut(Value),
    ) -> Result<(), crate::youtube_chat::OpenError> {
        use crate::youtube_chat::{OpenError, Splitter};
        use std::io::Read;
        self.charge("GET", "liveChat/messages/stream");
        let agent = stream_agent();
        let mut resp = self
            .send(|auth| {
                let mut req = agent
                    .get(&format!("{}/liveChat/messages/stream", self.stream_base))
                    .header("Authorization", auth)
                    // Uncompressed: a compressor in front of a stream may hold each message
                    // until it has enough to flush, which turns the push into batches (#539).
                    .header("Accept-Encoding", "identity")
                    .query("liveChatId", chat)
                    .query("part", "snippet")
                    .query("part", "authorDetails");
                if let Some(p) = page {
                    req = req.query("pageToken", p);
                }
                req.call()
            })
            .map_err(|e| OpenError::Other(format!("YouTube live chat: {e}")))?;
        let status = resp.status().as_u16();
        let mut reader = resp.body_mut().as_reader();
        let mut split = Splitter::default();
        let mut buf = [0u8; 8192];
        let mut first_error = None;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                // Whatever arrived before a cut is kept; the next open carries on from it.
                Err(e) if status == 200 => {
                    return Err(OpenError::Other(format!("YouTube live chat: {e}")));
                }
                Err(_) => break,
            };
            for v in split.feed(&buf[..n]) {
                if status == 200 {
                    each(v);
                } else if first_error.is_none() {
                    first_error = Some(v);
                }
            }
        }
        if status == 200 {
            Ok(())
        } else {
            Err(OpenError::from_status(
                status,
                &first_error.unwrap_or(Value::Null),
            ))
        }
    }

    /// Opens a poll in live chat `chat` (`liveChatMessages.insert`, a `pollEvent`; #443).
    /// Returns the poll message's id. Only the channel owner may, one poll per chat at a time.
    pub fn insert_poll(
        &self,
        chat: &str,
        question: &str,
        options: &[String],
    ) -> Result<String, String> {
        let body = json!({
            "snippet": {
                "liveChatId": chat,
                "type": "pollEvent",
                "pollDetails": { "metadata": {
                    "questionText": question,
                    "options": options.iter().map(|o| json!({ "optionText": o })).collect::<Vec<_>>(),
                }},
            }
        });
        let v = self.post("liveChat/messages", &[("part", "snippet")], Some(body))?;
        v["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "YouTube poll: the answer had no message id".into())
    }

    /// Closes poll message `id` (`liveChatMessages.transition`, `status=closed`) and returns
    /// its final tally, in option order (empty when YouTube didn't include one).
    pub fn close_poll(&self, id: &str) -> Result<Vec<u64>, String> {
        let v = self.post(
            "liveChat/messages/transition",
            &[("id", id), ("status", "closed"), ("part", "snippet")],
            None,
        )?;
        Ok(crate::youtube_chat::to_poll(&v)
            .map(|p| p.counts)
            .unwrap_or_default())
    }

    /// Video `id`'s live viewers (`videos.list?part=liveStreamingDetails`, 1 unit).
    pub fn live_viewers(&self, id: &str) -> Result<LiveViewers, crate::youtube_chat::OpenError> {
        let l = self.get_checked("videos", &[("part", "liveStreamingDetails"), ("id", id)])?;
        Ok(LiveViewers::from_videos(&l))
    }

    /// The newest Super Chats and Super Stickers sent to the signed-in channel, across its
    /// streams of the last five days (`superChatEvents.list?part=snippet`, 1 unit, one page of
    /// 50). For the live chat reader's backfill on start (#257).
    pub fn super_chat_events(&self) -> Result<Value, crate::youtube_chat::OpenError> {
        self.get_checked(
            "superChatEvents",
            &[("part", "snippet"), ("maxResults", "50")],
        )
    }

    /// The signed-in channel's newest public subscribers, newest first
    /// (`subscriptions.list?myRecentSubscribers=true`, 1 unit, one page of 50). A subscriber
    /// who keeps their subscriptions private never shows here. For the new-subscriber alerts
    /// (#546).
    pub fn recent_subscribers(&self) -> Result<Vec<Subscriber>, crate::youtube_chat::OpenError> {
        let l = self.get_checked(
            "subscriptions",
            &[
                ("part", "snippet,subscriberSnippet"),
                ("myRecentSubscribers", "true"),
                ("maxResults", "50"),
            ],
        )?;
        Ok(Subscriber::from_list(&l))
    }

    /// The signed-in channel's subscriber count (`channels.list?part=statistics&mine=true`,
    /// 1 unit). YouTube rounds it to 3 significant figures; `None` when the channel hides it.
    pub fn subscribers(&self) -> Result<Option<u64>, crate::youtube_chat::OpenError> {
        let l = self.get_checked("channels", &[("part", "statistics"), ("mine", "true")])?;
        let s = &l["items"][0]["statistics"];
        if s.is_null() {
            return Err(crate::youtube_chat::OpenError::Other(
                "YouTube channels: no channel for this sign-in".into(),
            ));
        }
        if s["hiddenSubscriberCount"] == true {
            return Ok(None);
        }
        s["subscriberCount"]
            .as_str()
            .and_then(|n| n.parse().ok())
            .or_else(|| s["subscriberCount"].as_u64())
            .map(Some)
            .ok_or_else(|| {
                crate::youtube_chat::OpenError::Other(
                    "YouTube channels: the answer had no subscriber count".into(),
                )
            })
    }

    /// A read whose failure says whether to sign in again or wait for the quota.
    fn get_checked(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, crate::youtube_chat::OpenError> {
        use crate::youtube_chat::OpenError;
        self.charge("GET", path);
        let mut resp = self
            .send(|auth| {
                let mut req = self
                    .agent
                    .get(&format!("{}/{path}", self.base))
                    .header("Authorization", auth);
                for (k, v) in query {
                    req = req.query(*k, *v);
                }
                req.call()
            })
            .map_err(|e| OpenError::Other(format!("YouTube {path}: {e}")))?;
        let status = resp.status().as_u16();
        let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        Err(match OpenError::from_status(status, &body) {
            OpenError::Other(_) | OpenError::Ended => {
                OpenError::Other(format!("YouTube {path}: {}", api_error(&body, status)))
            }
            e => e,
        })
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        self.charge("GET", path);
        let r = self.send(|auth| {
            let mut req = self
                .agent
                .get(&format!("{}/{path}", self.base))
                .header("Authorization", auth);
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            req.call()
        });
        read(r, path)
    }

    fn post(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, String> {
        self.charge("POST", path);
        let r = self.send(|auth| {
            let mut req = self
                .agent
                .post(&format!("{}/{path}", self.base))
                .header("Authorization", auth);
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            match &body {
                Some(b) => req.send_json(b),
                None => req.header("Content-Length", "0").send_empty(),
            }
        });
        read(r, path)
    }

    fn put(&self, path: &str, query: &[(&str, &str)], body: Value) -> Result<Value, String> {
        self.charge("PUT", path);
        let r = self.send(|auth| {
            let mut req = self
                .agent
                .put(&format!("{}/{path}", self.base))
                .header("Authorization", auth);
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            req.send_json(&body)
        });
        read(r, path)
    }

    /// Turn a broadcast's auto-stop off, so only a real end completes it: with it on, YouTube
    /// ends the broadcast whenever the stream stops — a QA stop or a dropped connection mid-show
    /// — and the key has nothing to go live on until another is scheduled.
    pub fn disable_auto_stop(&self, id: &str) -> Result<(), String> {
        let l = self.get("liveBroadcasts", &[("part", "contentDetails"), ("id", id)])?;
        let details = l["items"][0]["contentDetails"].clone();
        if details.is_null() {
            return Err(format!("broadcast {id} not found"));
        }
        self.put(
            "liveBroadcasts",
            &[("part", "contentDetails")],
            json!({ "id": id, "contentDetails": without_auto_stop(details) }),
        )
        .map(|_| ())
    }

    /// The `liveStream` whose key is `key`.
    fn stream_for(&self, key: &str) -> Result<String, String> {
        self.find_stream(key)?.ok_or_else(|| {
            "no YouTube stream key matches this destination's key — was it deleted in Studio?"
                .into()
        })
    }

    /// The signed-in channel's `liveStream` whose key is `key`, or `None` when none of its
    /// streams has that key: the key belongs to another channel, or was deleted (#555).
    pub fn find_stream(&self, key: &str) -> Result<Option<String>, String> {
        let list = self.get(
            "liveStreams",
            &[("part", "id,cdn"), ("mine", "true"), ("maxResults", "50")],
        )?;
        Ok(stream_with_key(&list, key))
    }

    /// A broadcast's title, description, privacy and tags.
    pub fn info(&self, id: &str) -> Result<Info, String> {
        let b = self.get("liveBroadcasts", &[("part", "snippet,status"), ("id", id)])?;
        let b = &b["items"][0];
        if b.is_null() {
            return Err(format!("broadcast {id} not found"));
        }
        // A broadcast is a video too, and only the video has tags.
        let v = self.get("videos", &[("part", "snippet"), ("id", id)])?;
        let category = match v["items"][0]["snippet"]["categoryId"].as_str() {
            Some(c) => self
                .categories(&[("id", c)])
                .ok()
                .and_then(|l| l.into_iter().next().map(|(_, name)| name))
                .unwrap_or_else(|| c.to_string()),
            None => String::new(),
        };
        Ok(Info {
            category,
            broadcast: id.to_string(),
            title: b["snippet"]["title"].as_str().unwrap_or_default().into(),
            description: b["snippet"]["description"]
                .as_str()
                .unwrap_or_default()
                .into(),
            privacy: b["status"]["privacyStatus"]
                .as_str()
                .unwrap_or_default()
                .into(),
            tags: strings(&v["items"][0]["snippet"]["tags"]),
        })
    }

    /// Change a broadcast's title, description, privacy or tags, then read it back.
    pub fn update_info(&self, id: &str, u: &InfoUpdate) -> Result<Info, String> {
        u.check()?;
        if u.title.is_some() || u.description.is_some() {
            let b = self.get("liveBroadcasts", &[("part", "snippet"), ("id", id)])?;
            let snippet = &b["items"][0]["snippet"];
            if snippet.is_null() {
                return Err(format!("broadcast {id} not found"));
            }
            self.put(
                "liveBroadcasts",
                &[("part", "snippet")],
                json!({ "id": id, "snippet": broadcast_snippet(snippet, u) }),
            )?;
        }
        if let Some(p) = &u.privacy {
            let b = self.get("liveBroadcasts", &[("part", "status"), ("id", id)])?;
            let mut status = b["items"][0]["status"].clone();
            status["privacyStatus"] = json!(p);
            self.put(
                "liveBroadcasts",
                &[("part", "status")],
                json!({ "id": id, "status": writable_status(&status) }),
            )?;
        }
        if u.tags.is_some() || u.category.is_some() {
            let category = u
                .category
                .as_deref()
                .map(|c| self.category_id(c))
                .transpose()?;
            // After the title: videos.update writes the whole snippet, title included.
            let v = self.get("videos", &[("part", "snippet"), ("id", id)])?;
            let snippet = &v["items"][0]["snippet"];
            if snippet.is_null() {
                return Err(format!("video {id} not found"));
            }
            self.put(
                "videos",
                &[("part", "snippet")],
                json!({ "id": id, "snippet": video_snippet(snippet, u.tags.as_deref(), category.as_deref()) }),
            )?;
        }
        self.info(id)
    }

    /// Writes `chapters` into the marked chapters block of video `id`'s description (#688):
    /// the block that's there is replaced, or one goes at the end, and nothing else in the
    /// description or the snippet changes ([`castwright_core::recap::set_block`]). One
    /// `videos.list` (1 unit) and, unless the description already says exactly this, one
    /// `videos.update` (50 units); refused without calling YouTube when the day's quota
    /// hasn't that much left. Returns whether the description changed.
    pub fn write_chapters(&self, id: &str, chapters: &str) -> Result<bool, String> {
        const COST: u64 = 1 + 50;
        if !self.quota_left(COST) {
            return Err(format!(
                "YouTube's daily quota hasn't the {COST} units writing chapters takes; try again after midnight Pacific"
            ));
        }
        let v = self.get("videos", &[("part", "snippet"), ("id", id)])?;
        let snippet = &v["items"][0]["snippet"];
        if snippet.is_null() {
            return Err(format!("video {id} not found (or it isn't this channel's)"));
        }
        let old = snippet["description"].as_str().unwrap_or_default();
        let new = castwright_core::recap::set_block(old, Some(chapters))?;
        if new == old {
            return Ok(false);
        }
        let mut snippet = video_snippet(snippet, None, None);
        snippet["description"] = json!(new);
        self.put(
            "videos",
            &[("part", "snippet")],
            json!({ "id": id, "snippet": snippet }),
        )?;
        Ok(true)
    }

    /// Video categories as (id, name), filtered by `query` (`id`, or `regionCode`).
    fn categories(&self, query: &[(&str, &str)]) -> Result<Vec<(String, String)>, String> {
        let mut q = vec![("part", "snippet")];
        q.extend_from_slice(query);
        let l = self.get("videoCategories", &q)?;
        Ok(l["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| {
                        Some((
                            c["id"].as_str()?.to_string(),
                            c["snippet"]["title"].as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The id of the category `name` (or `name` itself, if it's already an id).
    fn category_id(&self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.chars().all(|c| c.is_ascii_digit()) {
            return Ok(name.to_string());
        }
        let all = self.categories(&[("regionCode", "US")])?;
        pick_category(&all, name)
    }

    /// The signed-in channel's title.
    pub fn channel(&self) -> Result<String, String> {
        Ok(self.channel_info()?.1)
    }

    /// The signed-in channel's id and title.
    pub fn channel_info(&self) -> Result<(String, String), String> {
        let l = self.get("channels", &[("part", "snippet"), ("mine", "true")])?;
        let item = &l["items"][0];
        Ok((
            item["id"].as_str().unwrap_or_default().to_string(),
            item["snippet"]["title"]
                .as_str()
                .unwrap_or("(no channel)")
                .to_string(),
        ))
    }

    /// What a go-live would use for `key`, without changing anything: the bound broadcast, or
    /// `None` when one would be created.
    pub fn inspect(&self, key: &str) -> Result<Option<Broadcast>, String> {
        let stream_id = self.stream_for(key)?;
        self.inspect_stream(&stream_id)
    }

    /// [`Self::inspect`] for the `liveStream` already found.
    pub fn inspect_stream(&self, stream_id: &str) -> Result<Option<Broadcast>, String> {
        let stream_id = stream_id.to_string();
        let mut candidates = Vec::new();
        for status in ["active", "upcoming"] {
            let list = self.get(
                "liveBroadcasts",
                &[
                    ("part", "id,snippet,contentDetails,status"),
                    ("broadcastStatus", status),
                    ("broadcastType", "all"),
                    ("maxResults", "50"),
                ],
            )?;
            candidates.extend(list["items"].as_array().cloned().unwrap_or_default());
        }
        let picked = pick_bound(&candidates, &stream_id);
        if picked.is_none() {
            for b in bound_elsewhere(&candidates, &stream_id) {
                tracing::info!(broadcast = %b, stream = %stream_id, "youtube: skipping a broadcast bound to another stream key");
            }
        }
        Ok(picked)
    }

    /// Make sure a broadcast is bound to `key`, creating and binding one if none is.
    pub fn prepare(&self, key: &str, template: &Template) -> Result<Broadcast, String> {
        let stream_id = self.stream_for(key)?;
        self.prepare_on(&stream_id, template)
    }

    /// [`Self::prepare`] for the `liveStream` already found (#555: the go-live's session found
    /// it, and checked it's the signed-in channel's).
    pub fn prepare_on(&self, stream_id: &str, template: &Template) -> Result<Broadcast, String> {
        if let Some(mut b) = self.inspect_stream(stream_id)? {
            if b.auto_stop {
                match self.disable_auto_stop(&b.id) {
                    Ok(()) => b.auto_stop = false,
                    Err(e) => {
                        tracing::warn!(broadcast = %b.id, "youtube: couldn't turn auto-stop off: {e}")
                    }
                }
            }
            return Ok(b);
        }
        let stream_id = stream_id.to_string();
        // Nothing waiting: make one from the template, falling back on the latest broadcast's
        // settings (what Studio's "Reuse settings" does).
        let latest = self
            .get(
                "liveBroadcasts",
                &[
                    ("part", "snippet,status"),
                    ("broadcastStatus", "all"),
                    ("broadcastType", "all"),
                    ("maxResults", "1"),
                ],
            )
            .ok()
            .and_then(|l| l["items"].get(0).cloned());
        let body = new_broadcast(template, latest.as_ref(), now_rfc3339());
        let title = body["snippet"]["title"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let made = self.post(
            "liveBroadcasts",
            &[("part", "id,snippet,contentDetails,status")],
            Some(body),
        )?;
        let id = made["id"]
            .as_str()
            .ok_or("YouTube created a broadcast but sent no id")?
            .to_string();
        self.post(
            "liveBroadcasts/bind",
            &[
                ("id", &id),
                ("part", "id,contentDetails"),
                ("streamId", &stream_id),
            ],
            None,
        )?;
        Ok(Broadcast {
            id,
            title,
            stream_id,
            source: "created",
            auto_stop: false,
            monitor: false,
            privacy: made["status"]["privacyStatus"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            latency: template.latency.api_value().to_string(),
        })
    }

    /// The broadcast's life-cycle status (`ready`, `testing`, `live`, `complete`, …).
    pub fn life_cycle(&self, id: &str) -> Result<String, String> {
        let l = self.get("liveBroadcasts", &[("part", "status"), ("id", id)])?;
        Ok(l["items"][0]["status"]["lifeCycleStatus"]
            .as_str()
            .unwrap_or("gone")
            .to_string())
    }

    /// What YouTube says about the stream it ingests: its `streamStatus` (`active` once video
    /// arrives), `healthStatus.status` and the configuration issues it lists (a keyframe gap
    /// that's too long, a bitrate that's too low, …).
    pub fn stream_status(&self, stream_id: &str) -> Result<StreamStatus, String> {
        let l = self.get("liveStreams", &[("part", "status"), ("id", stream_id)])?;
        Ok(StreamStatus::from_list(&l))
    }

    /// Whether YouTube is receiving video on the stream.
    pub fn stream_active(&self, stream_id: &str) -> Result<bool, String> {
        Ok(self.stream_status(stream_id)?.status == "active")
    }

    /// Move broadcast `id` to `to` (`testing`, `live`, `complete`). A refusal carries
    /// YouTube's own reason (`errorStreamInactive`, `invalidTransition`, …).
    pub fn transition(&self, id: &str, to: &str) -> Result<(), Refusal> {
        let path = "liveBroadcasts/transition";
        self.charge("POST", path);
        let r = self.send(|auth| {
            self.agent
                .post(&format!("{}/{path}", self.base))
                .header("Authorization", auth)
                .query("broadcastStatus", to)
                .query("id", id)
                .query("part", "status")
                .header("Content-Length", "0")
                .send_empty()
        });
        let mut resp = r.map_err(|e| Refusal {
            reason: "network".into(),
            message: format!("YouTube {path}: {e}"),
        })?;
        let status = resp.status().as_u16();
        let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(Refusal::from_answer(&body, status))
        }
    }

    /// Read the bound stream's status into `p`: whether YouTube receives video, its health and
    /// the configuration issues it lists (each logged once through `once`). True when this
    /// read is the first to find the stream `active`.
    fn read_stream(
        &self,
        b: &Broadcast,
        start: std::time::Instant,
        p: &mut Progress,
        once: &mut dyn FnMut(String) -> bool,
    ) -> bool {
        match self.stream_status(&b.stream_id) {
            Ok(st) => {
                for issue in &st.issues {
                    if once(format!("issue:{issue}")) {
                        tracing::warn!(broadcast = %b.id, "youtube stream: {issue}");
                    }
                }
                let active = st.status == "active";
                let arrived = active && !p.receiving;
                if arrived {
                    let after = start.elapsed().as_secs();
                    tracing::info!(broadcast = %b.id, stream = %b.stream_id, after_s = after, "youtube: receiving video");
                    p.active_after_s.get_or_insert(after);
                }
                p.receiving = active;
                p.stream = Some(st.status);
                p.health = st.health;
                p.issues = st.issues;
                arrived
            }
            Err(e) => {
                if once(format!("read:{e}")) {
                    tracing::warn!(broadcast = %b.id, "youtube: couldn't read the stream's status: {e}");
                }
                p.read_error = Some(e);
                false
            }
        }
    }

    /// Whether the day's quota has `units` left (always, without a ledger).
    fn quota_left(&self, units: u64) -> bool {
        self.ledger.as_ref().is_none_or(|l| l.left() >= units)
    }

    /// Put the broadcast on air once YouTube receives the video, if auto-start hasn't, and keep
    /// at it for as long as `keep_going` says the output is live (#512). Each poll reads the
    /// broadcast's life cycle (1 unit) and, while it waits, the stream's status (1 unit); a
    /// transition (50 units) is only tried while the stream is active, backing off after each
    /// refusal, and never once the day's quota is down to what ending the broadcast needs.
    /// `kick` (a manual retry) polls and tries a transition at once, active or not.
    ///
    /// `progress` hears every poll. Ok once the broadcast is `live` or `liveStarting`.
    pub fn bring_on_air(
        &self,
        b: &Broadcast,
        pace: &Pace,
        keep_going: &dyn Fn() -> bool,
        kick: &std::sync::atomic::AtomicBool,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<Progress, OnAirEnd> {
        self.bring_on_air_on(&SystemClock, b, pace, keep_going, kick, progress)
    }

    /// [`Self::bring_on_air`] on `clock`, which paces its polls and retries. A test hands in
    /// a clock it moves itself, so the schedule doesn't depend on how fast the runner is.
    pub fn bring_on_air_on(
        &self,
        clock: &dyn Clock,
        b: &Broadcast,
        pace: &Pace,
        keep_going: &dyn Fn() -> bool,
        kick: &std::sync::atomic::AtomicBool,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<Progress, OnAirEnd> {
        use std::sync::atomic::Ordering;
        let start = clock.now();
        let mut p = Progress::default();
        // What's been logged at WARN: each distinct reason once, the rest at DEBUG.
        let mut logged = std::collections::HashSet::new();
        let mut once = |key: String| logged.insert(key);
        let mut gap = pace.poll;
        let mut retry = pace.retry;
        let mut next_try = start;
        let mut forced = kick.swap(false, Ordering::SeqCst);
        loop {
            if !keep_going() {
                return Err(OnAirEnd::Stopped(Box::new(p)));
            }
            let now = clock.now();
            match self.life_cycle(&b.id) {
                Err(e) => {
                    if once(format!("read:{e}")) {
                        tracing::warn!(broadcast = %b.id, "youtube: couldn't read the broadcast's status: {e}");
                    }
                    p.read_error = Some(e);
                }
                Ok(lc) => {
                    p.read_error = None;
                    if lc != p.life_cycle {
                        tracing::info!(broadcast = %b.id, from = %p.life_cycle, to = %lc, "youtube broadcast life cycle");
                        p.life_cycle = lc.clone();
                    }
                    match lc.as_str() {
                        "live" | "liveStarting" => {
                            // Auto-start can beat the polls: the stream turned active between
                            // two reads, and the last one saw it `inactive`. Read it once more,
                            // so `/live` and the log say what YouTube is actually getting, not
                            // what it had before the video arrived (#517).
                            if !p.receiving {
                                self.read_stream(b, start, &mut p, &mut once);
                            }
                            progress(&p);
                            return Ok(p);
                        }
                        "complete" | "revoked" | "gone" => {
                            return Err(OnAirEnd::Ended(format!(
                                "the broadcast is {lc} — schedule a new one"
                            )));
                        }
                        "ready" | "testing" => {
                            if self.read_stream(b, start, &mut p, &mut once) {
                                // Video just arrived: try now, from the shortest wait.
                                next_try = now;
                                retry = pace.retry;
                            }
                            // With a monitor stream YouTube wants a test phase first.
                            let to = match (lc.as_str(), b.monitor) {
                                ("ready", true) => "testing",
                                _ => "live",
                            };
                            if (p.receiving || forced) && now >= next_try {
                                // Keep one transition's worth for ending the broadcast.
                                if !self.quota_left(2 * TRANSITION_COST) {
                                    if !p.quota_held {
                                        tracing::warn!(broadcast = %b.id, "youtube: today's quota is nearly spent; not asking YouTube to go live");
                                    }
                                    p.quota_held = true;
                                } else {
                                    p.quota_held = false;
                                    p.attempts += 1;
                                    match self.transition(&b.id, to) {
                                        Ok(()) => {
                                            tracing::info!(broadcast = %b.id, to, "youtube: transition accepted");
                                            p.refused = None;
                                            next_try = now + pace.retry;
                                            gap = pace.poll;
                                        }
                                        // Already on its way there.
                                        Err(r) if r.reason == "redundantTransition" => {
                                            p.refused = None;
                                            next_try = now + pace.retry;
                                            gap = pace.poll;
                                        }
                                        Err(r) => {
                                            if once(format!("refused:{}", r.reason)) {
                                                tracing::warn!(broadcast = %b.id, to, reason = %r.reason, "youtube refused the transition: {}", r.message);
                                            } else {
                                                tracing::debug!(broadcast = %b.id, to, reason = %r.reason, "youtube refused the transition again");
                                            }
                                            p.refused = Some(r);
                                            next_try = now + retry;
                                            retry = (retry * 2).min(pace.retry_max);
                                        }
                                    }
                                }
                            }
                        }
                        // `created` (not bound yet), `testStarting`: wait.
                        _ => {}
                    }
                }
            }
            forced = false;
            progress(&p);
            let due = clock.now() + gap;
            while clock.now() < due {
                if !keep_going() {
                    return Err(OnAirEnd::Stopped(Box::new(p)));
                }
                if kick.swap(false, Ordering::SeqCst) {
                    tracing::info!(broadcast = %b.id, "youtube: retrying now");
                    forced = true;
                    next_try = clock.now();
                    retry = pace.retry;
                    gap = pace.poll;
                    break;
                }
                clock.sleep(pace.tick.min(due.saturating_duration_since(clock.now())));
            }
            if clock.now().saturating_duration_since(start) >= pace.fast_for {
                gap = (gap * 2).min(pace.poll_max);
            }
        }
    }
}

impl Api {
    /// After [`Api::bring_on_air`] returns at `liveStarting`, keep reading the life cycle (1
    /// unit each, on `pace.poll`) until YouTube says `live` or anything else, so `/live`
    /// doesn't keep the starting status for the whole stream (#587). `seen` hears each new
    /// life cycle. Gives up after `pace.fast_for`, or once `keep_going` says the output's off
    /// air. Returns the last life cycle read.
    pub fn follow_to_live(
        &self,
        id: &str,
        pace: &Pace,
        keep_going: &dyn Fn() -> bool,
        seen: &mut dyn FnMut(&str),
    ) -> Option<String> {
        use std::time::Instant;
        let start = Instant::now();
        let mut last: Option<String> = None;
        while keep_going() && start.elapsed() < pace.fast_for {
            let due = Instant::now() + pace.poll;
            while Instant::now() < due {
                if !keep_going() {
                    return last;
                }
                std::thread::sleep(pace.tick.min(due.saturating_duration_since(Instant::now())));
            }
            match self.life_cycle(id) {
                Ok(lc) => {
                    if last.as_deref() != Some(lc.as_str()) {
                        tracing::info!(broadcast = %id, to = %lc, "youtube broadcast life cycle");
                        seen(&lc);
                    }
                    let done = lc != "liveStarting";
                    last = Some(lc);
                    if done {
                        return last;
                    }
                }
                Err(e) => {
                    tracing::debug!(broadcast = %id, "youtube: couldn't read the broadcast's status: {e}")
                }
            }
        }
        last
    }
}

/// Where [`Api::bring_on_air_on`] reads the time and waits.
pub trait Clock {
    fn now(&self) -> std::time::Instant;
    fn sleep(&self, d: Duration);
}

/// The real time: [`std::time::Instant::now`] and [`std::thread::sleep`].
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
    }
}

/// What a `liveBroadcasts.transition` costs.
const TRANSITION_COST: u64 = 50;

/// How [`Api::bring_on_air`] paces itself.
#[derive(Debug, Clone)]
pub struct Pace {
    /// The gap between polls at first.
    pub poll: Duration,
    /// After this long, the gap doubles on each poll…
    pub fast_for: Duration,
    /// …up to this.
    pub poll_max: Duration,
    /// The wait after a refused transition, doubling on each refusal…
    pub retry: Duration,
    /// …up to this.
    pub retry_max: Duration,
    /// How often it checks for off-air and a manual retry while it waits.
    pub tick: Duration,
}

impl Default for Pace {
    /// 5 s polls for the first two minutes, then out to one a minute (2 units a minute); a
    /// refused transition waits 15 s, then twice as long each time, up to 10 min (at most 6
    /// tries, 300 units, an hour).
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            fast_for: Duration::from_secs(120),
            poll_max: Duration::from_secs(60),
            retry: Duration::from_secs(15),
            retry_max: Duration::from_secs(600),
            tick: Duration::from_millis(250),
        }
    }
}

/// Why YouTube said no: its reason code (`errorStreamInactive`, `invalidTransition`,
/// `quotaExceeded`, …, or `network`) and its message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Refusal {
    pub reason: String,
    pub message: String,
}

impl Refusal {
    fn from_answer(body: &Value, status: u16) -> Self {
        Self {
            reason: body["error"]["errors"][0]["reason"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {status}")),
            message: api_error(body, status),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.reason)
    }
}

/// A `liveStreams.list?part=status` item, boiled down.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamStatus {
    /// `active`, `inactive`, `ready`, `created`, `error`, or `gone` when YouTube lists none.
    pub status: String,
    /// `good`, `ok`, `bad`, `noData`.
    pub health: Option<String>,
    /// Each configuration issue as `type: description`.
    pub issues: Vec<String>,
}

impl StreamStatus {
    fn from_list(l: &Value) -> Self {
        let st = &l["items"][0]["status"];
        let issues = st["healthStatus"]["configurationIssues"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|i| {
                        let kind = i["type"].as_str()?;
                        Some(match i["description"].as_str().or(i["reason"].as_str()) {
                            Some(d) if !d.is_empty() => format!("{kind}: {d}"),
                            _ => kind.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            status: st["streamStatus"].as_str().unwrap_or("gone").to_string(),
            health: st["healthStatus"]["status"].as_str().map(str::to_string),
            issues,
        }
    }
}

/// Where [`Api::bring_on_air`] has got to, for `/live` and the log.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Progress {
    /// The broadcast's `lifeCycleStatus`, as last read.
    pub life_cycle: String,
    /// The bound stream's `streamStatus`, as last read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    /// YouTube is receiving video (the stream is `active`).
    pub receiving: bool,
    /// The stream's health, as YouTube rates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The configuration issues YouTube lists for the stream.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
    /// How many seconds in the stream first read `active`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_after_s: Option<u64>,
    /// Transitions asked for.
    pub attempts: u32,
    /// YouTube's latest refusal, cleared when one is accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refusal>,
    /// The latest failure to read a status (the network, the quota), cleared by a good read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    /// Transitions are held back: today's quota is down to what ending the broadcast needs.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub quota_held: bool,
}

impl Progress {
    /// Why the broadcast isn't live yet, in a sentence.
    pub fn summary(&self) -> String {
        let stream = self.stream.as_deref().unwrap_or("unknown");
        let mut s = match (self.receiving, &self.refused) {
            (true, None) => "YouTube is receiving video but the broadcast isn't live yet".into(),
            (true, Some(r)) => {
                format!("YouTube is receiving video but refused to put the broadcast on air: {r}")
            }
            (false, None) => {
                format!("YouTube isn't receiving video on this stream key yet (stream `{stream}`)")
            }
            (false, Some(r)) => format!(
                "YouTube isn't receiving video on this stream key (stream `{stream}`) and refused to go live: {r}"
            ),
        };
        if self.quota_held {
            s.push_str("; today's YouTube quota is nearly spent, so Castwright stopped asking");
        }
        if let Some(e) = &self.read_error {
            s.push_str(&format!("; the last status check failed: {e}"));
        }
        s
    }
}

/// Why [`Api::bring_on_air`] stopped short of live.
#[derive(Debug, Clone, PartialEq)]
pub enum OnAirEnd {
    /// The broadcast ended or went away: nothing more to try.
    Ended(String),
    /// The output went off air first; where it had got to.
    Stopped(Box<Progress>),
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// For `streamList`: the server holds each open for about 10 s (a 30 s deadline at most),
/// pushing messages as they come. The body is read as it arrives, never to its end first.
fn stream_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// A response body as JSON, or YouTube's own error message.
fn read(
    r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<Value, String> {
    let mut resp = r.map_err(|e| format!("YouTube {what}: {e}"))?;
    let status = resp.status();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!(
            "YouTube {what}: {}",
            api_error(&body, status.as_u16())
        ))
    }
}

fn api_error(body: &Value, status: u16) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["error_description"].as_str())
        .or_else(|| body["error"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

/// How long an access token lasts when Google doesn't say (it always has: ~3599 s).
const TOKEN_LIFE: Duration = Duration::from_secs(3600);
/// After a failed renewal, how long the old token is used before trying again.
const RENEW_RETRY: Duration = Duration::from_secs(30);

/// How to sign in again, and the token in hand (#528).
struct Auth {
    /// The token endpoint and the sign-in; `None` for a token that's never renewed.
    renew: Option<(String, Credentials)>,
    now: std::sync::Mutex<Token>,
}

struct Token {
    access: String,
    /// When to get a new one: 80% into its life, so a slow renewal still beats the lapse.
    renew_at: Option<std::time::Instant>,
}

/// A refresh's answer.
struct Fresh {
    access: String,
    scopes: Vec<String>,
    life: Duration,
}

impl Fresh {
    fn renew_at(&self) -> std::time::Instant {
        std::time::Instant::now() + self.life.mul_f64(0.8)
    }
}

/// A fresh access token for `c`, how long it lasts and the scopes Google says it carries.
fn refresh(agent: &ureq::Agent, token_url: &str, c: &Credentials) -> Result<Fresh, String> {
    let r = agent.post(token_url).send_form([
        ("client_id", c.client_id.as_str()),
        ("client_secret", c.client_secret.as_str()),
        ("refresh_token", c.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ]);
    let body = read(r, "sign-in")
        .map_err(|e| format!("{e} — sign in again with `castwright-engine youtube-login`"))?;
    let token = body["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or("YouTube sign-in: no access token in the answer")?;
    let scopes = body["scope"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let life = body["expires_in"]
        .as_u64()
        .map_or(TOKEN_LIFE, Duration::from_secs);
    Ok(Fresh {
        access: token,
        scopes,
        life,
    })
}

/// Whether a YouTube sign-in is stored (reads the keyring).
pub fn stored() -> bool {
    load().is_ok()
}

/// The stored sign-in's client, if `youtube-login` can reuse it: a desktop one, not the
/// limited-input client a desk sign-in used. Errors when the keyring can't be read.
pub fn stored_login_client() -> Result<Option<(String, String)>, String> {
    let Some(raw) = crate::secrets::load_sign_in(KEYRING_ACCOUNT)? else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<Credentials>(&raw)
        .ok()
        .filter(|c| !c.device)
        .map(|c| (c.client_id, c.client_secret)))
}

/// The sign-in stored in the keyring now (#555): read again at every go-live and every
/// off-air stream info call, so a switch made while the engine runs is what they use.
pub fn stored_credentials() -> Result<Credentials, String> {
    load()
}

fn load() -> Result<Credentials, String> {
    let raw = crate::secrets::load_sign_in(KEYRING_ACCOUNT)?.ok_or_else(|| {
        "not signed in to YouTube — run `castwright-engine youtube-login`".to_string()
    })?;
    serde_json::from_str(&raw).map_err(|_| {
        "the stored YouTube sign-in is unreadable — run `castwright-engine youtube-login`".into()
    })
}

/// One of the channel's newest subscribers, from [`Api::recent_subscribers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscriber {
    /// The subscription's own id: new for each subscribe, so a resubscribe is new again.
    pub id: String,
    /// The subscriber's channel id, if they have a channel.
    pub channel: Option<String>,
    /// The subscriber's channel name.
    pub name: String,
    /// When they subscribed, RFC 3339.
    pub at: Option<String>,
}

impl Subscriber {
    /// A `subscriptions.list` answer's items, in YouTube's order. Items without an id or a
    /// name are left out.
    pub fn from_list(v: &Value) -> Vec<Subscriber> {
        let text = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        v["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| {
                        Some(Subscriber {
                            id: text(&i["id"])?,
                            channel: text(&i["subscriberSnippet"]["channelId"]),
                            name: text(&i["subscriberSnippet"]["title"])?,
                            at: text(&i["snippet"]["publishedAt"]),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Where a broadcast's video stands, from `videos.list?part=liveStreamingDetails`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LiveViewers {
    /// On air with this many watching.
    Live(u64),
    /// On air, but YouTube gives no count (the channel hides it).
    Hidden,
    /// Not on air yet.
    NotStarted,
    /// Over, or the video is gone.
    Ended,
}

impl LiveViewers {
    pub fn from_videos(list: &Value) -> Self {
        let item = &list["items"][0];
        if item.is_null() {
            return Self::Ended;
        }
        let d = &item["liveStreamingDetails"];
        let has = |k: &str| d[k].as_str().is_some_and(|s| !s.is_empty());
        if has("actualEndTime") {
            return Self::Ended;
        }
        if !has("actualStartTime") {
            return Self::NotStarted;
        }
        // A string in the API; a number is taken too.
        match d["concurrentViewers"]
            .as_str()
            .and_then(|n| n.parse().ok())
            .or_else(|| d["concurrentViewers"].as_u64())
        {
            Some(n) => Self::Live(n),
            None => Self::Hidden,
        }
    }
}

/// A broadcast's title, description, privacy, tags and category.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct Info {
    pub broadcast: String,
    pub title: String,
    pub description: String,
    pub privacy: String,
    pub tags: Vec<String>,
    /// The category's name, like `Science & Technology`.
    pub category: String,
}

/// A change to a broadcast's info. Fields left `None` stay as they are.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfoUpdate {
    pub title: Option<String>,
    pub description: Option<String>,
    /// `public`, `unlisted` or `private`.
    pub privacy: Option<String>,
    pub tags: Option<Vec<String>>,
    /// A video category, by name (`Science & Technology`) or id (`28`).
    pub category: Option<String>,
}

impl InfoUpdate {
    /// `self` with every field `later` gives replaced by it.
    pub fn merge(&mut self, later: &InfoUpdate) {
        let later = later.clone();
        self.title = later.title.or(self.title.take());
        self.description = later.description.or(self.description.take());
        self.privacy = later.privacy.or(self.privacy.take());
        self.tags = later.tags.or(self.tags.take());
        self.category = later.category.or(self.category.take());
    }

    /// YouTube's rules, checked here so the answer says which field is wrong.
    pub fn check(&self) -> Result<(), String> {
        if let Some(t) = &self.title {
            if t.trim().is_empty() {
                return Err("the title can't be empty".into());
            }
            if t.chars().count() > 100 {
                return Err("the title is over 100 characters".into());
            }
            if t.contains(['<', '>']) {
                return Err("the title can't have < or >".into());
            }
        }
        if self.category.as_ref().is_some_and(|c| c.trim().is_empty()) {
            return Err("the category can't be empty".into());
        }
        if let Some(d) = &self.description {
            if d.len() > 5000 {
                return Err("the description is over 5000 bytes".into());
            }
            if d.contains(['<', '>']) {
                return Err("the description can't have < or >".into());
            }
        }
        if let Some(p) = &self.privacy
            && !matches!(p.as_str(), "public" | "unlisted" | "private")
        {
            return Err(format!("privacy `{p}` isn't public, unlisted or private"));
        }
        if let Some(tags) = &self.tags {
            // YouTube counts a tag with a space as if it were quoted.
            let total: usize = tags
                .iter()
                .map(|t| t.chars().count() + if t.contains(' ') { 2 } else { 0 })
                .sum::<usize>()
                + tags.len().saturating_sub(1);
            if total > 500 {
                return Err("the tags come to over 500 characters".into());
            }
            if tags
                .iter()
                .any(|t| t.trim().is_empty() || t.contains(['<', '>', ',']))
            {
                return Err("a tag is empty or has <, > or a comma".into());
            }
        }
        Ok(())
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// A broadcast's snippet to send back with `u`'s title and description: only the fields
/// `liveBroadcasts.update` takes, and the start time it requires.
fn broadcast_snippet(current: &Value, u: &InfoUpdate) -> Value {
    let mut s = json!({
        "title": u.title.as_deref().or(current["title"].as_str()).unwrap_or_default(),
        "description": u
            .description
            .as_deref()
            .or(current["description"].as_str())
            .unwrap_or_default(),
        "scheduledStartTime": current["scheduledStartTime"],
    });
    if let Some(end) = current["scheduledEndTime"].as_str() {
        s["scheduledEndTime"] = json!(end);
    }
    s
}

/// A broadcast's `status` with only the fields `liveBroadcasts.update` takes.
fn writable_status(current: &Value) -> Value {
    let mut s = json!({ "privacyStatus": current["privacyStatus"] });
    if let Some(k) = current["selfDeclaredMadeForKids"].as_bool() {
        s["selfDeclaredMadeForKids"] = json!(k);
    }
    s
}

/// The id of the category called `name` (any case) among `all`, or why there's none.
fn pick_category(all: &[(String, String)], name: &str) -> Result<String, String> {
    all.iter()
        .find(|(_, n)| n.eq_ignore_ascii_case(name))
        .map(|(id, _)| id.clone())
        .ok_or_else(|| {
            let names: Vec<_> = all.iter().map(|(_, n)| n.as_str()).collect();
            format!(
                "YouTube has no category called `{name}` (there's {})",
                names.join(", ")
            )
        })
}

/// A video's snippet to send back with new `tags` and `category`: `videos.update` replaces
/// the whole snippet and needs the title and category, so everything writable is kept as it was.
fn video_snippet(current: &Value, tags: Option<&[String]>, category: Option<&str>) -> Value {
    let mut s = serde_json::Map::new();
    for k in [
        "title",
        "description",
        "categoryId",
        "defaultLanguage",
        "defaultAudioLanguage",
    ] {
        if !current[k].is_null() {
            s.insert(k.into(), current[k].clone());
        }
    }
    match tags {
        Some(t) => {
            s.insert("tags".into(), json!(t));
        }
        None if !current["tags"].is_null() => {
            s.insert("tags".into(), current["tags"].clone());
        }
        None => {}
    }
    if let Some(c) = category {
        s.insert("categoryId".into(), json!(c));
    }
    Value::Object(s)
}

/// The id of the stream whose ingestion key is `key`.
fn stream_with_key(list: &Value, key: &str) -> Option<String> {
    list["items"].as_array()?.iter().find_map(|s| {
        (s["cdn"]["ingestionInfo"]["streamName"].as_str() == Some(key))
            .then(|| s["id"].as_str().map(str::to_string))
            .flatten()
    })
}

/// The broadcast to use from those listed: one already on air on this stream, else the
/// soonest scheduled one bound to it.
///
/// A broadcast bound to a different stream is skipped, never rebound (#517). It belongs to
/// another key — another encoder, or one set up in Studio — and rebinding would take it away
/// from that key; a live one would lose its video mid-stream. With nothing waiting on this
/// key, [`Api::prepare`] makes a new broadcast and binds that.
fn pick_bound(items: &[Value], stream_id: &str) -> Option<Broadcast> {
    let bound = |b: &&Value| b["contentDetails"]["boundStreamId"].as_str() == Some(stream_id);
    let state = |b: &Value| {
        b["status"]["lifeCycleStatus"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    let on_air = items.iter().filter(bound).find(|b| {
        matches!(
            state(b).as_str(),
            "live" | "liveStarting" | "testing" | "testStarting"
        )
    });
    let (b, source) = match on_air {
        Some(b) => (b, "live"),
        None => (
            items
                .iter()
                .filter(bound)
                .filter(|b| matches!(state(b).as_str(), "ready" | "created"))
                .min_by_key(|b| {
                    b["snippet"]["scheduledStartTime"]
                        .as_str()
                        .unwrap_or("~")
                        .to_string()
                })?,
            "scheduled",
        ),
    };
    Some(Broadcast {
        id: b["id"].as_str()?.to_string(),
        title: b["snippet"]["title"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        // The broadcast's own binding, which `bound` checked is the key's stream.
        stream_id: b["contentDetails"]["boundStreamId"].as_str()?.to_string(),
        source,
        auto_stop: b["contentDetails"]["enableAutoStop"].as_bool() == Some(true),
        monitor: b["contentDetails"]["monitorStream"]["enableMonitorStream"].as_bool()
            == Some(true),
        privacy: b["status"]["privacyStatus"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        latency: b["contentDetails"]["latencyPreference"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    })
}

/// The ids of the listed broadcasts bound to a stream other than `stream_id`, for the log: why
/// a go-live made a new broadcast while one was scheduled.
fn bound_elsewhere<'a>(items: &'a [Value], stream_id: &str) -> Vec<&'a str> {
    items
        .iter()
        .filter(|b| {
            b["contentDetails"]["boundStreamId"]
                .as_str()
                .is_some_and(|s| s != stream_id)
        })
        .filter_map(|b| b["id"].as_str())
        .collect()
}

/// A broadcast's `contentDetails` ready to send back with auto-stop off: the fields YouTube
/// sets itself are dropped, everything else is kept as it was.
fn without_auto_stop(mut details: Value) -> Value {
    if let Some(d) = details.as_object_mut() {
        d.remove("boundStreamId");
        d.remove("boundStreamLastUpdateTimeMs");
        d.insert("enableAutoStop".into(), Value::Bool(false));
    }
    details
}

/// How long a YouTube output's push waits for its broadcast to be bound before it starts
/// anyway (#523).
pub const BIND_WAIT: Duration = Duration::from_secs(15);

/// A YouTube output's push, held until its broadcast is bound (#523). YouTube's auto-start only
/// fires when the stream goes active with a broadcast already bound to it. Bind after the
/// video arrives and it never fires, and with auto-start on, YouTube refuses a manual
/// `transition` with `invalidTransition`: the broadcast sits in `ready` for good. So go-live
/// finds or creates and binds the broadcast first, then releases the push.
///
/// The push starts exactly once: on [`Self::release`] after the bind (or after it failed —
/// the stream still goes out), or when the wait runs out ([`Self::release_after`]), whichever
/// comes first. A clone shares the same push.
#[derive(Clone)]
pub struct HeldPush(std::sync::Arc<std::sync::Mutex<Option<StartPush>>>);

type StartPush = Box<dyn FnOnce() + Send>;

impl HeldPush {
    pub fn new(start: impl FnOnce() + Send + 'static) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Some(Box::new(
            start,
        )))))
    }

    /// Start the push now, unless it already started. True if this call started it.
    pub fn release(&self) -> bool {
        // Taken under the lock, run outside it.
        let start = self.0.lock().unwrap().take();
        start.map(|f| f()).is_some()
    }

    /// Never start the push (#555: the key isn't the signed-in channel's). True if it was
    /// still held, so nothing went out; false if it had started already.
    pub fn cancel(&self) -> bool {
        self.0.lock().unwrap().take().is_some()
    }

    /// Whether the push is still held.
    pub fn held(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    /// Start the push after `wait` if nothing released it sooner: a slow or hung YouTube API
    /// delays the YouTube output by at most `wait`, never for good. `on_timeout` runs only if
    /// this is what started it.
    pub fn release_after(
        &self,
        wait: Duration,
        on_timeout: impl FnOnce() + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        self.release_when(move || std::thread::sleep(wait), on_timeout)
    }

    /// [`Self::release_after`] with the wait handed in: the push starts once `wait` returns,
    /// if nothing released it sooner. A test passes a wait it ends itself, so it decides
    /// which comes first instead of racing a timer. The handle joins once the wait has ended
    /// and the push (or nothing) has started.
    pub fn release_when(
        &self,
        wait: impl FnOnce() + Send + 'static,
        on_timeout: impl FnOnce() + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        let me = self.clone();
        std::thread::spawn(move || {
            wait();
            if me.release() {
                on_timeout();
            }
        })
    }
}

/// The insert body for a new broadcast. Auto-start puts it on air as soon as video arrives;
/// auto-stop is off, so only a real end (not a QA stop) completes it. The latency is the
/// template's. DVR stays on at every latency: YouTube's docs don't restrict it, only
/// captions, >1080p and a broadcast delay, none of which this sets.
fn new_broadcast(t: &Template, latest: Option<&Value>, start: String) -> Value {
    let from_latest = |path: [&str; 2]| {
        latest
            .and_then(|l| l[path[0]][path[1]].as_str())
            .map(str::to_string)
    };
    let title = t
        .title
        .clone()
        .or_else(|| from_latest(["snippet", "title"]))
        .unwrap_or_else(|| "Live".into());
    let description = t
        .description
        .clone()
        .or_else(|| from_latest(["snippet", "description"]))
        .unwrap_or_default();
    let privacy = t
        .privacy
        .clone()
        .or_else(|| from_latest(["status", "privacyStatus"]))
        .unwrap_or_else(|| "public".into());
    json!({
        "snippet": { "title": title, "description": description, "scheduledStartTime": start },
        "status": { "privacyStatus": privacy, "selfDeclaredMadeForKids": false },
        "contentDetails": {
            "enableAutoStart": true,
            "enableAutoStop": false,
            "enableDvr": true,
            "latencyPreference": t.latency.api_value(),
            "monitorStream": { "enableMonitorStream": false }
        }
    })
}

/// Now as RFC 3339 UTC, to the second.
fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    rfc3339(secs)
}

use castwright_core::stream_events::rfc3339;

// ---------- sign-in ----------

/// `castwright-engine youtube-login`: sign in to YouTube once and keep the result in the
/// keyring. Reads the OAuth client's id and secret (a Google Cloud "Desktop app" client with
/// the YouTube Data API enabled) from stdin, one per line, unless a sign-in is already stored,
/// whose client is reused. Opens the consent page and waits for Google to redirect back to a
/// loopback port.
pub fn login(client: Option<(String, String)>) -> Result<(), String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    use std::io::{BufRead, Read, Write};

    let (client_id, client_secret) = match client.or_else(|| stored_login_client().ok().flatten()) {
        Some(c) => c,
        None => return Err("no OAuth client given".into()),
    };
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = b64.encode(random(32)?);
    let state = b64.encode(random(16)?);
    let challenge = b64.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().map_err(|e| e.to_string())?.port()
    );
    let url = format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        enc(&client_id),
        enc(&redirect),
        enc(SCOPE)
    );
    eprintln!(
        "Opening YouTube's sign-in page. If no browser opens, visit this on this computer:\n\n{url}\n"
    );
    let _ = std::process::Command::new("xdg-open")
        .arg(&url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    // Wait for the redirect itself; anything else that connects (a port check, a favicon
    // request) is turned away rather than ending the sign-in.
    let (mut conn, query) = loop {
        let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = std::io::BufReader::new(conn.try_clone().map_err(|e| e.to_string())?)
            .read_line(&mut line);
        let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = conn.read(&mut [0u8; 4096]);
        let query = line
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.split_once('?'))
            .map(|(_, q)| q.to_string())
            .unwrap_or_default();
        if query.contains("state=") {
            break (conn, query);
        }
        let _ = conn
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    let param = |name: &str| {
        query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == name).then(|| dec(v))
        })
    };
    let reply = |conn: &mut std::net::TcpStream, msg: &str| {
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Castwright</title><p style=\"font:16px system-ui;margin:3rem\">{msg}</p>"
        );
        let _ = write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    };
    if param("state").as_deref() != Some(state.as_str()) {
        reply(
            &mut conn,
            "That sign-in didn't come from this request. Run it again.",
        );
        return Err("the redirect's state didn't match".into());
    }
    let Some(code) = param("code") else {
        let why = param("error").unwrap_or_else(|| "no code".into());
        reply(&mut conn, "YouTube sign-in was cancelled.");
        return Err(format!("sign-in refused: {why}"));
    };
    let agent = agent();
    let r = agent.post(TOKEN_URL).send_form([
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("code", code.as_str()),
        ("code_verifier", verifier.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("grant_type", "authorization_code"),
    ]);
    let body = read(r, "sign-in")?;
    let Some(refresh_token) = body["refresh_token"].as_str() else {
        reply(
            &mut conn,
            "YouTube didn't grant offline access. Run the sign-in again.",
        );
        return Err("no refresh token in the answer".into());
    };
    let creds = Credentials {
        client_id,
        client_secret,
        refresh_token: refresh_token.to_string(),
        device: false,
    };
    crate::secrets::store_sign_in(
        KEYRING_ACCOUNT,
        &serde_json::to_string(&creds).map_err(|e| e.to_string())?,
    )?;
    reply(
        &mut conn,
        "Castwright is signed in to YouTube. You can close this tab.",
    );
    Ok(())
}

// ---------- sign-in from the desk: Google's device flow (#272) ----------

/// What to tell someone who has no limited-input client yet.
pub const NO_DEVICE_CLIENT: &str = "no YouTube client for signing in from the desk: create an OAuth client of type \"TVs and Limited Input devices\" in Google Cloud Console (same project, YouTube Data API v3 enabled), then store it on the engine's machine with `castwright-engine youtube-device-client`, or set `[youtube] device_client_id` and `device_client_secret_ref` in the config. Until then, `castwright-engine youtube-login` still signs in on the engine's machine";

/// The limited-input client for the device flow: the config's `[youtube] device_client_id`
/// with `device_client_secret_ref` (`keyring:…` or `env:…`, like a stream key), else the
/// keyring's `castwright/youtube-device-client`. Looked up on each sign-in, so storing it
/// needs no restart. Errors say what to set up, never what a secret is.
pub fn device_client(extra: &toml::Table) -> Result<Client, String> {
    let yt = extra.get("youtube");
    let field = |k: &str| {
        yt.and_then(|t| t.get(k))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    match (field("device_client_id"), field("device_client_secret_ref")) {
        (Some(client_id), Some(r)) => {
            let client_secret = crate::secrets::resolve(&r)
                .map_err(|e| format!("the YouTube device client's secret ({r}): {e}"))?;
            Ok(Client {
                client_id,
                client_secret: client_secret.trim().to_string(),
            })
        }
        (Some(_), None) => Err(
            "`[youtube] device_client_id` is set but `device_client_secret_ref` isn't: point it at the secret, e.g. \"keyring:castwright/youtube-device-secret\" or \"env:YOUTUBE_DEVICE_SECRET\"".into(),
        ),
        (None, Some(_)) => Err(
            "`[youtube] device_client_secret_ref` is set but `device_client_id` isn't".into(),
        ),
        (None, None) => {
            // Under the sign-in service, so CASTWRIGHT_KEYRING_SERVICE moves it too (#276).
            let raw = crate::secrets::load_sign_in(DEVICE_CLIENT_ACCOUNT)?
                .ok_or_else(|| NO_DEVICE_CLIENT.to_string())?;
            serde_json::from_str::<Client>(&raw)
                .ok()
                .filter(|c| !c.client_id.is_empty() && !c.client_secret.is_empty())
                .ok_or_else(|| {
                    "the stored YouTube device client is unreadable — store it again with `castwright-engine youtube-device-client`".into()
                })
        }
    }
}

/// Keep the limited-input client in the keyring (`castwright-engine youtube-device-client`).
pub fn store_device_client(c: &Client) -> Result<(), String> {
    crate::secrets::store_sign_in(
        DEVICE_CLIENT_ACCOUNT,
        &serde_json::to_string(c).map_err(|e| e.to_string())?,
    )
}

/// A device-flow code: what the person types, where, and for how long. The device code
/// itself is a secret and stays in here.
#[derive(Clone)]
pub struct DeviceCode {
    device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    interval: Duration,
    expires: std::time::Instant,
}

impl std::fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceCode")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .finish_non_exhaustive()
    }
}

impl DeviceCode {
    /// How long the code has left.
    pub fn expires_in(&self) -> Duration {
        self.expires
            .saturating_duration_since(std::time::Instant::now())
    }
}

/// Why a device-flow sign-in couldn't start.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceStartError {
    /// Google won't run the device flow for this client: the wrong type, or a bad id or
    /// secret. Something to set up, not to retry.
    Client(String),
    /// The network, or Google's own error.
    Other(String),
}

/// An OAuth error answer: its `error` code and description, whatever the HTTP status.
fn oauth_answer(
    r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Result<Value, (String, String)>, String> {
    let mut resp = r.map_err(|e| format!("Google: {e}"))?;
    let status = resp.status();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(Ok(body));
    }
    let code = body["error"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    let why = body["error_description"]
        .as_str()
        .or_else(|| body["error"]["message"].as_str())
        .unwrap_or_default()
        .to_string();
    Ok(Err((code, why)))
}

/// Start a device-flow sign-in with the limited-input `client`.
pub fn start_device_login(
    endpoints: &Endpoints,
    client: &Client,
) -> Result<DeviceCode, DeviceStartError> {
    let scope = DEVICE_SCOPES.join(" ");
    let r = agent().post(&endpoints.device).send_form([
        ("client_id", client.client_id.as_str()),
        ("scope", scope.as_str()),
    ]);
    let body = match oauth_answer(r).map_err(DeviceStartError::Other)? {
        Ok(b) => b,
        Err((code, why)) if matches!(code.as_str(), "invalid_client" | "unauthorized_client") => {
            return Err(DeviceStartError::Client(format!(
                "Google refused the YouTube device client ({code}{}): it must be an OAuth client of type \"TVs and Limited Input devices\", stored with `castwright-engine youtube-device-client`",
                if why.is_empty() {
                    String::new()
                } else {
                    format!(": {why}")
                }
            )));
        }
        Err((code, why)) => {
            return Err(DeviceStartError::Other(format!(
                "Google sign-in: {code}{}",
                if why.is_empty() {
                    String::new()
                } else {
                    format!(": {why}")
                }
            )));
        }
    };
    let s = |k: &str| body[k].as_str().map(str::to_string);
    let device_code = s("device_code").ok_or_else(|| {
        DeviceStartError::Other("Google sign-in: no device code in the answer".into())
    })?;
    let user_code = s("user_code").ok_or_else(|| {
        DeviceStartError::Other("Google sign-in: no user code in the answer".into())
    })?;
    // Google says `verification_url`; the RFC says `verification_uri`.
    let verification_uri = s("verification_url")
        .or_else(|| s("verification_uri"))
        .unwrap_or_else(|| "https://www.google.com/device".into());
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        interval: Duration::from_secs(body["interval"].as_u64().unwrap_or(5).max(1)),
        expires: std::time::Instant::now()
            + Duration::from_secs(body["expires_in"].as_u64().unwrap_or(1800)),
    })
}

/// Poll until the code is approved, declined or runs out, or `cancel` is set. Returns the
/// sign-in to keep, made with `client` (so refreshes use the same client).
pub fn poll_device_login(
    endpoints: &Endpoints,
    client: &Client,
    code: &DeviceCode,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Credentials, crate::twitch::LoginEnd> {
    use crate::twitch::LoginEnd;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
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
        let r = agent.post(&endpoints.token).send_form([
            ("client_id", client.client_id.as_str()),
            ("client_secret", client.client_secret.as_str()),
            ("device_code", code.device_code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ]);
        match oauth_answer(r) {
            Ok(Ok(b)) => {
                let refresh_token = b["refresh_token"].as_str().ok_or_else(|| {
                    LoginEnd::Failed("YouTube sign-in: no refresh token in the answer".into())
                })?;
                return Ok(Credentials {
                    client_id: client.client_id.clone(),
                    client_secret: client.client_secret.clone(),
                    refresh_token: refresh_token.to_string(),
                    device: true,
                });
            }
            Ok(Err((code, why))) => match code.as_str() {
                "authorization_pending" => {}
                "slow_down" => wait += Duration::from_secs(5),
                "access_denied" => return Err(LoginEnd::Denied),
                "expired_token" => return Err(LoginEnd::Expired),
                _ => {
                    return Err(LoginEnd::Failed(format!(
                        "Google sign-in: {code}{}",
                        if why.is_empty() {
                            String::new()
                        } else {
                            format!(": {why}")
                        }
                    )));
                }
            },
            // The network: try again on the next poll, until the code runs out.
            Err(e) => tracing::debug!("youtube sign-in poll: {e}"),
        }
    }
}

pub(crate) fn random(n: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| e.to_string())?;
    Ok(b)
}

/// Percent-encode a query value.
pub(crate) fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Decode a percent-encoded query value.
pub(crate) fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                Err(_) => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_changes_are_checked_against_youtubes_rules() {
        let ok = InfoUpdate {
            title: Some("Fixing a G11 PSU".into()),
            privacy: Some("unlisted".into()),
            tags: Some(vec!["board repair".into(), "electronics".into()]),
            ..Default::default()
        };
        assert!(ok.check().is_ok());
        let bad = |u: InfoUpdate| u.check().unwrap_err();
        assert!(
            bad(InfoUpdate {
                title: Some("x".repeat(101)),
                ..Default::default()
            })
            .contains("100")
        );
        assert!(
            bad(InfoUpdate {
                title: Some("a <b>".into()),
                ..Default::default()
            })
            .contains("<")
        );
        assert!(
            bad(InfoUpdate {
                privacy: Some("friends".into()),
                ..Default::default()
            })
            .contains("friends")
        );
        assert!(
            bad(InfoUpdate {
                tags: Some(vec!["x".repeat(60); 9]),
                ..Default::default()
            })
            .contains("500")
        );
        assert!(
            serde_json::from_value::<InfoUpdate>(json!({"titel": "x"})).is_err(),
            "a misspelt field is refused"
        );
    }

    #[test]
    fn updates_send_back_only_writable_fields_and_keep_the_rest() {
        let current = json!({"title": "Old", "description": "D", "scheduledStartTime": "2026-12-05T00:00:00Z",
                             "channelId": "c", "thumbnails": {}, "publishedAt": "x"});
        let u = InfoUpdate {
            title: Some("New".into()),
            ..Default::default()
        };
        assert_eq!(
            broadcast_snippet(&current, &u),
            json!({"title": "New", "description": "D", "scheduledStartTime": "2026-12-05T00:00:00Z"})
        );
        let video = json!({"title": "New", "description": "D", "categoryId": "28", "channelId": "c",
                           "tags": ["old"], "liveBroadcastContent": "upcoming"});
        assert_eq!(
            video_snippet(&video, Some(&["repair".into()]), None),
            json!({"title": "New", "description": "D", "categoryId": "28", "tags": ["repair"]})
        );
        assert_eq!(
            video_snippet(&video, None, Some("27")),
            json!({"title": "New", "description": "D", "categoryId": "27", "tags": ["old"]})
        );
        let all = [
            ("27".to_string(), "Education".to_string()),
            ("28".to_string(), "Science & Technology".to_string()),
        ];
        assert_eq!(pick_category(&all, "science & technology"), Ok("28".into()));
        let e = pick_category(&all, "Repair").unwrap_err();
        assert!(e.contains("Education, Science & Technology"), "{e}");
        assert_eq!(
            writable_status(
                &json!({"privacyStatus": "unlisted", "lifeCycleStatus": "ready",
                                    "selfDeclaredMadeForKids": false})
            ),
            json!({"privacyStatus": "unlisted", "selfDeclaredMadeForKids": false})
        );
    }

    #[test]
    fn the_stream_is_found_by_its_key() {
        let list = json!({"items": [
            {"id": "s1", "cdn": {"ingestionInfo": {"streamName": "aaaa"}}},
            {"id": "s2", "cdn": {"ingestionInfo": {"streamName": "bbbb"}}}
        ]});
        assert_eq!(stream_with_key(&list, "bbbb").as_deref(), Some("s2"));
        assert_eq!(stream_with_key(&list, "cccc"), None);
    }

    fn b(id: &str, stream: &str, state: &str, start: &str, auto_stop: bool) -> Value {
        json!({"id": id, "snippet": {"title": format!("t-{id}"), "scheduledStartTime": start},
               "contentDetails": {"boundStreamId": stream, "enableAutoStop": auto_stop},
               "status": {"lifeCycleStatus": state}})
    }

    #[test]
    fn a_live_broadcast_wins_then_the_soonest_scheduled_one() {
        let items = [
            b("later", "s1", "ready", "2026-12-05T00:00:00Z", false),
            b("soon", "s1", "ready", "2026-12-03T00:00:00Z", true),
            b("other-key", "s2", "live", "2026-12-01T00:00:00Z", false),
        ];
        let got = pick_bound(&items, "s1").unwrap();
        assert_eq!(
            (got.id.as_str(), got.source, got.auto_stop),
            ("soon", "scheduled", true)
        );

        let mut with_live = items.to_vec();
        with_live.push(b("now", "s1", "live", "2026-12-02T00:00:00Z", false));
        assert_eq!(pick_bound(&with_live, "s1").unwrap().source, "live");
        assert_eq!(pick_bound(&items, "s3"), None, "nothing bound to this key");
        assert!(!got.monitor);
        let mut studio = b("studio", "s4", "ready", "2026-12-03T00:00:00Z", false);
        studio["contentDetails"]["monitorStream"] = json!({"enableMonitorStream": true});
        assert!(
            pick_bound(&[studio], "s4").unwrap().monitor,
            "Studio's monitor stream is read"
        );
    }

    #[test]
    fn ended_broadcasts_are_never_picked() {
        let items = [b("done", "s1", "complete", "2026-12-02T00:00:00Z", true)];
        assert_eq!(pick_bound(&items, "s1"), None);
    }

    #[test]
    fn a_new_broadcast_reuses_the_latest_settings_and_never_auto_stops() {
        let latest = json!({"snippet": {"title": "Work from THE BENCH", "description": "repairs"},
                            "status": {"privacyStatus": "unlisted"}});
        let t = Template {
            privacy: Some("public".into()),
            ..Template::default()
        };
        let body = new_broadcast(&t, Some(&latest), "2026-12-03T05:00:00Z".into());
        assert_eq!(body["snippet"]["title"], "Work from THE BENCH");
        assert_eq!(body["snippet"]["description"], "repairs");
        assert_eq!(
            body["status"]["privacyStatus"], "public",
            "the template wins"
        );
        assert_eq!(body["contentDetails"]["enableAutoStart"], true);
        assert_eq!(body["contentDetails"]["enableAutoStop"], false);

        let fresh = new_broadcast(&Template::default(), None, "x".into());
        assert_eq!(
            (
                fresh["snippet"]["title"].as_str(),
                fresh["status"]["privacyStatus"].as_str()
            ),
            (Some("Live"), Some("public"))
        );
    }

    #[test]
    fn a_new_broadcast_asks_for_the_templates_latency_and_keeps_dvr() {
        use castwright_core::model::YouTubeLatency as L;
        let fresh = new_broadcast(&Template::default(), None, "x".into());
        assert_eq!(fresh["contentDetails"]["latencyPreference"], "ultraLow");
        for (latency, sent) in [
            (L::Normal, "normal"),
            (L::Low, "low"),
            (L::UltraLow, "ultraLow"),
        ] {
            let t = Template {
                latency,
                ..Template::default()
            };
            let d = &new_broadcast(&t, None, "x".into())["contentDetails"];
            assert_eq!(d["latencyPreference"], sent);
            assert_eq!(d["enableDvr"], true, "DVR stays on at {sent}");
            assert!(
                d.get("enableLowLatency").is_none(),
                "ultraLow wants it absent"
            );
            assert!(d["monitorStream"].get("broadcastStreamDelayMs").is_none());
        }
    }

    #[test]
    fn auto_stop_is_turned_off_and_the_rest_kept() {
        let d = json!({"boundStreamId": "s1", "boundStreamLastUpdateTimeMs": "x", "enableAutoStop": true,
                       "enableAutoStart": true, "enableDvr": true, "monitorStream": {"enableMonitorStream": true}});
        let out = without_auto_stop(d);
        assert_eq!(out["enableAutoStop"], false);
        assert_eq!(out["enableAutoStart"], true);
        assert_eq!(out["monitorStream"]["enableMonitorStream"], true);
        assert!(
            out.get("boundStreamId").is_none() && out.get("boundStreamLastUpdateTimeMs").is_none()
        );
    }

    #[test]
    fn query_values_round_trip() {
        let s = "http://127.0.0.1:5555/a b&c";
        assert_eq!(dec(&enc(s)), s);
        assert_eq!(dec("4%2F0Ab-x"), "4/0Ab-x");
    }
    #[test]
    fn a_sign_in_stored_before_the_device_flow_still_reads_and_youtube_login_reuses_it() {
        let old: Credentials =
            serde_json::from_str(r#"{"client_id":"desk","client_secret":"s","refresh_token":"r"}"#)
                .unwrap();
        assert!(!old.device);
        // Written back unchanged: no `device` key for a desktop sign-in.
        assert!(!serde_json::to_string(&old).unwrap().contains("device"));
        let dev = Credentials {
            device: true,
            ..old.clone()
        };
        let back: Credentials =
            serde_json::from_str(&serde_json::to_string(&dev).unwrap()).unwrap();
        assert!(back.device);
        // Debug never shows a secret.
        let shown = format!(
            "{dev:?} {:?}",
            Client {
                client_id: "id".into(),
                client_secret: "CLIENT-SECRET".into(),
            }
        );
        assert!(
            !shown.contains("CLIENT-SECRET")
                && !shown.contains("\"s\"")
                && !shown.contains("\"r\""),
            "{shown}"
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn the_device_client_comes_from_the_config_with_its_secret_by_reference() {
        let table = |t: &str| t.parse::<toml::Table>().unwrap();
        // SAFETY: test setup of a variable no other test reads.
        unsafe { std::env::set_var("CW_TEST_YT_DEVICE_SECRET", "tv-secret\n") };
        let c = device_client(&table(
            "[youtube]\ndevice_client_id = \"tv-id\"\ndevice_client_secret_ref = \"env:CW_TEST_YT_DEVICE_SECRET\"",
        ))
        .unwrap();
        assert_eq!(
            c,
            Client {
                client_id: "tv-id".into(),
                client_secret: "tv-secret".into(),
            }
        );
        let e = device_client(&table("[youtube]\ndevice_client_id = \"tv-id\"")).unwrap_err();
        assert!(e.contains("device_client_secret_ref"), "{e}");
        let e = device_client(&table(
            "[youtube]\ndevice_client_secret_ref = \"env:CW_TEST_YT_DEVICE_SECRET\"",
        ))
        .unwrap_err();
        assert!(e.contains("device_client_id"), "{e}");
        let e = device_client(&table(
            "[youtube]\ndevice_client_id = \"tv-id\"\ndevice_client_secret_ref = \"env:CW_TEST_YT_UNSET_9\"",
        ))
        .unwrap_err();
        assert!(
            e.contains("CW_TEST_YT_UNSET_9") && !e.contains("tv-secret"),
            "{e}"
        );
    }
}

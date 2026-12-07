// SPDX-License-Identifier: AGPL-3.0-or-later
//! YouTube broadcasts (castwright/castwright#98). YouTube only shows a stream key's video when
//! a broadcast is bound to that key, and a scheduled broadcast is single-use: once it ends,
//! the key goes nowhere until someone schedules another in Studio. So before going live,
//! Castwright finds the broadcast bound to the destination's key — the one already live, or
//! the next scheduled one — or creates and binds a new one, and once the video arrives it puts
//! the broadcast on air itself if auto-start didn't.
//!
//! Signing in: `castwright-engine youtube-login` (an installed-app OAuth flow with PKCE on a
//! loopback port). The client id, secret and refresh token are kept together in the keyring as
//! `castwright/youtube-oauth`; nothing is written to the config.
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
/// Where the sign-in lives in the keyring.
pub const KEYRING_ACCOUNT: &str = "youtube-oauth";

/// The sign-in kept in the keyring.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

/// The broadcast a go-live uses.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Broadcast {
    pub id: String,
    pub title: String,
    /// The `liveStream` it's bound to (the destination's key).
    #[serde(skip)]
    pub stream_id: String,
    /// `created` (made by Castwright for this go-live), `scheduled` or `live`.
    pub source: &'static str,
    /// The broadcast ends when the stream stops (set in Studio). A short test stop then uses
    /// the broadcast up.
    pub auto_stop: bool,
}

/// What to use for a broadcast Castwright creates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Template {
    pub title: Option<String>,
    pub description: Option<String>,
    pub privacy: Option<String>,
}

pub struct Api {
    agent: ureq::Agent,
    token: String,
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
        let creds = load()?;
        let agent = agent();
        let token = refresh(&agent, &creds)?;
        Ok(Self {
            agent,
            token,
            base: API.into(),
            stream_base: STREAM_API.into(),
            ledger: crate::youtube_chat::shared_ledger(),
        })
    }

    /// An API at `base` (both hosts) with an access token already in hand, counting into
    /// `ledger`. For tests against a local stand-in.
    pub fn at(
        base: &str,
        token: &str,
        ledger: Option<std::sync::Arc<crate::youtube_chat::Ledger>>,
    ) -> Self {
        Self {
            agent: agent(),
            token: token.into(),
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
        let mut req = stream_agent()
            .get(&format!("{}/liveChat/messages/stream", self.stream_base))
            .header("Authorization", &format!("Bearer {}", self.token))
            .query("liveChatId", chat)
            .query("part", "snippet")
            .query("part", "authorDetails");
        if let Some(p) = page {
            req = req.query("pageToken", p);
        }
        let mut resp = req
            .call()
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

    /// Video `id`'s live viewers (`videos.list?part=liveStreamingDetails`, 1 unit).
    pub fn live_viewers(&self, id: &str) -> Result<LiveViewers, crate::youtube_chat::OpenError> {
        let l = self.get_checked("videos", &[("part", "liveStreamingDetails"), ("id", id)])?;
        Ok(LiveViewers::from_videos(&l))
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
        let mut req = self
            .agent
            .get(&format!("{}/{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        let mut resp = req
            .call()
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
        let mut req = self
            .agent
            .get(&format!("{}/{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        read(req.call(), path)
    }

    fn post(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, String> {
        self.charge("POST", path);
        let mut req = self
            .agent
            .post(&format!("{}/{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        let r = match body {
            Some(b) => req.send_json(b),
            None => req.header("Content-Length", "0").send_empty(),
        };
        read(r, path)
    }

    fn put(&self, path: &str, query: &[(&str, &str)], body: Value) -> Result<Value, String> {
        self.charge("PUT", path);
        let mut req = self
            .agent
            .put(&format!("{}/{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        read(req.send_json(body), path)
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
        let list = self.get(
            "liveStreams",
            &[("part", "id,cdn"), ("mine", "true"), ("maxResults", "50")],
        )?;
        stream_with_key(&list, key).ok_or_else(|| {
            "no YouTube stream key matches this destination's key — was it deleted in Studio?"
                .into()
        })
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
        let l = self.get("channels", &[("part", "snippet"), ("mine", "true")])?;
        Ok(l["items"][0]["snippet"]["title"]
            .as_str()
            .unwrap_or("(no channel)")
            .to_string())
    }

    /// What a go-live would use for `key`, without changing anything: the bound broadcast, or
    /// `None` when one would be created.
    pub fn inspect(&self, key: &str) -> Result<Option<Broadcast>, String> {
        let stream_id = self.stream_for(key)?;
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
        Ok(pick_bound(&candidates, &stream_id))
    }

    /// Make sure a broadcast is bound to `key`, creating and binding one if none is.
    pub fn prepare(&self, key: &str, template: &Template) -> Result<Broadcast, String> {
        if let Some(mut b) = self.inspect(key)? {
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
        let stream_id = self.stream_for(key)?;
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

    /// Whether YouTube is receiving video on the stream.
    pub fn stream_active(&self, stream_id: &str) -> Result<bool, String> {
        let l = self.get("liveStreams", &[("part", "status"), ("id", stream_id)])?;
        Ok(l["items"][0]["status"]["streamStatus"].as_str() == Some("active"))
    }

    pub fn transition(&self, id: &str, to: &str) -> Result<(), String> {
        self.post(
            "liveBroadcasts/transition",
            &[("broadcastStatus", to), ("id", id), ("part", "status")],
            None,
        )
        .map(|_| ())
    }

    /// Once the video arrives, put the broadcast on air if auto-start hasn't. Returns the last
    /// status seen. Gives up after `within`.
    pub fn bring_on_air(&self, b: &Broadcast, within: Duration) -> Result<String, String> {
        let until = std::time::Instant::now() + within;
        let mut last = String::new();
        while std::time::Instant::now() < until {
            last = self.life_cycle(&b.id)?;
            match last.as_str() {
                "live" | "liveStarting" => return Ok(last),
                "complete" | "revoked" | "gone" => {
                    return Err(format!("the broadcast is {last} — schedule a new one"));
                }
                "ready" if self.stream_active(&b.stream_id)? => {
                    // Straight to live works when the broadcast has no monitor stream; with one
                    // YouTube wants a test phase first.
                    if self.transition(&b.id, "live").is_err() {
                        let _ = self.transition(&b.id, "testing");
                    }
                }
                "testing" => {
                    let _ = self.transition(&b.id, "live");
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        Err(format!("still `{last}` after {}s", within.as_secs()))
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// For `streamList`: the server holds each open for about 10 s, pushing messages as they come.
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

fn refresh(agent: &ureq::Agent, c: &Credentials) -> Result<String, String> {
    let r = agent.post(TOKEN_URL).send_form([
        ("client_id", c.client_id.as_str()),
        ("client_secret", c.client_secret.as_str()),
        ("refresh_token", c.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ]);
    let body = read(r, "sign-in")
        .map_err(|e| format!("{e} — sign in again with `castwright-engine youtube-login`"))?;
    body["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "YouTube sign-in: no access token in the answer".into())
}

fn load() -> Result<Credentials, String> {
    let raw = crate::secrets::resolve(&format!("keyring:castwright/{KEYRING_ACCOUNT}")).map_err(
        |_| "not signed in to YouTube — run `castwright-engine youtube-login`".to_string(),
    )?;
    serde_json::from_str(&raw).map_err(|_| {
        "the stored YouTube sign-in is unreadable — run `castwright-engine youtube-login`".into()
    })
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
        stream_id: stream_id.to_string(),
        source,
        auto_stop: b["contentDetails"]["enableAutoStop"].as_bool() == Some(true),
    })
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

/// The insert body for a new broadcast. Auto-start puts it on air as soon as video arrives;
/// auto-stop is off, so only a real end (not a QA stop) completes it.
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
            "latencyPreference": "normal",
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

    let (client_id, client_secret) =
        match client.or_else(|| load().ok().map(|c| (c.client_id, c.client_secret))) {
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
    };
    crate::secrets::store(
        KEYRING_ACCOUNT,
        &serde_json::to_string(&creds).map_err(|e| e.to_string())?,
    )?;
    reply(
        &mut conn,
        "Castwright is signed in to YouTube. You can close this tab.",
    );
    Ok(())
}

fn random(n: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| e.to_string())?;
    Ok(b)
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

/// Decode a percent-encoded query value.
fn dec(s: &str) -> String {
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
            title: None,
            description: None,
            privacy: Some("public".into()),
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
}

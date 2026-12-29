// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream events over the API (#215): the follows, subs, gifts, cheers, Super Chats and raids
//! the engine's [`Store`] holds, for the desk's hit list and for overlays.
//!
//! - Events: `stream.event` (each new one), `stream.ack` (one ticked off or back on),
//!   `stream.removed` (a moderator's removal, below), `stream.linked` (below) and
//!   `stream.totals` (after a change, at most four a second).
//! - Gifts (#254): a gifted sub or membership is a `sub` or `member` event with
//!   `gifted: true` and, once its gift is known, `gift_of: <the gift's id>`. Show it under that
//!   gift, or as its own row when there's no such gift in the list. When recipients arrived
//!   before their gift, the gift's `stream.event` is followed by `stream.linked`
//!   {gift: id, recipients: [id…]}: set `gift_of` on those. Recipients never count toward the
//!   totals or the leaderboards; the gift already does.
//! - `stream.removed` {hidden: [id…], messages: [id…]}: drop the `hidden` events from the hit
//!   list and every overlay, and drop the message text of the `messages` ones. It carries
//!   engine ids only, never a name. Hidden events are never served again (`hello`,
//!   `stream-events.get`); they still count in the totals, but their user leaves both
//!   leaderboards and the raid list, so a `stream.totals` follows. See
//!   [`castwright_core::stream_events`] for the rules.
//! - `stream-events.get` / `GET /stream-events` {since?, kinds?, limit?}: the open session's
//!   events, oldest first, with its totals and both leaderboards.
//! - `GET /stream-events/totals`: the totals and leaderboards alone.
//! - Both, `hello` and `stream.totals` also carry `credits`, this stream's (or the last
//!   ended one's) end-of-stream credits ([`crate::credits`]).
//! - `stream-events.ack` {id, ack}: tick one off the hit list.
//! - `stream-events.test` {kind, platform?, user?, amount?, message?}: a fake event for
//!   trying overlays, flagged `test`, never in the totals; works off air too.
//! - `stream-events.publish` and `POST /stream-events`: an event from a producer outside the
//!   engine (duplexchat, a donation relay, a script), checked against the model. With a
//!   plugin's token it needs `events:publish:<platform>`, and for Twitch and YouTube the
//!   events slot too ([`crate::providers`], #238): anyone else gets `{accepted: false,
//!   reason: "not-provider"}`, counted in `plugin.<id>.dropped`, and so does a redelivery
//!   (`duplicate`). The engine sets `id`, `gift_of`, `ack`, `hidden`, `message_removed` and
//!   `test`. With the API token the platform is always `external`, as before.
//! - `stream-events.remove` {platform, user, message_id?, event_id?}: a moderator's removal
//!   from the same provider, under the same rules.
//! - The engine's own Twitch and YouTube events ([`crate::Api::record_stream_event`]) are
//!   dropped while the platform's events slot isn't `engine`.
//!
//! A session opens when the stream goes live and closes when it ends with the broadcast. An
//! end that keeps the broadcast (`end_broadcast: false`) keeps the session too, so the next
//! go-live carries on its totals. After every change the `session.*` data keys follow the
//! totals. Goals ([`crate::goals`]) follow the same events: a `goals` event goes with each
//! `stream.totals`, and a test event sends `goals.test` instead.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Tokio's, so a test on a paused clock decides when each window ends.
use tokio::time::Instant;

use axum::http::StatusCode;
use castwright_core::stream_events::{
    Amount, Kind, Platform, Recorded, Removal, Store, StreamEvent, StreamEventError, User,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Role;
use crate::{ApiError, AppState, Reply};

/// What `hello` and `stream-events.get` send when no limit is asked for.
pub(crate) const RECENT: usize = 50;
/// The most events one `stream-events.get` returns.
const MAX_LIMIT: usize = 1000;
/// `stream.totals` goes out at most this often.
const TOTALS_EVERY: Duration = Duration::from_millis(250);

pub(crate) type SharedStore = Arc<Mutex<Store>>;

/// Holds `stream.totals` back to [`TOTALS_EVERY`].
#[derive(Default)]
pub(crate) struct Throttle {
    last: Option<Instant>,
    pending: bool,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn store_error(e: StreamEventError) -> ApiError {
    match e {
        StreamEventError::NotLive => ApiError::new(
            StatusCode::CONFLICT,
            "not live: only test events are taken off air",
        ),
        e @ StreamEventError::Io { .. } => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `stream-events.get`'s parameters.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct GetParams {
    /// Only events with a larger id.
    #[serde(default)]
    pub since: Option<u64>,
    /// Only these kinds.
    #[serde(default)]
    pub kinds: Option<Vec<Kind>>,
    /// The most recent this many (default [`RECENT`]).
    #[serde(default)]
    pub limit: Option<usize>,
}

impl GetParams {
    /// From a query string: `since=12&kinds=gift,cheer&limit=20`.
    pub(crate) fn from_query(
        q: &std::collections::HashMap<String, String>,
    ) -> Result<Self, ApiError> {
        let bad = |what: &str| ApiError::new(StatusCode::BAD_REQUEST, format!("bad `{what}`"));
        let since = q
            .get("since")
            .map(|s| s.parse().map_err(|_| bad("since")))
            .transpose()?;
        let limit = q
            .get("limit")
            .map(|s| s.parse().map_err(|_| bad("limit")))
            .transpose()?;
        let kinds = q
            .get("kinds")
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.split(',')
                    .map(|k| serde_json::from_value(Value::String(k.trim().into())))
                    .collect::<Result<Vec<Kind>, _>>()
                    .map_err(|_| bad("kinds"))
            })
            .transpose()?;
        Ok(Self {
            since,
            kinds,
            limit,
        })
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct AckParams {
    pub id: u64,
    #[serde(default = "yes")]
    pub ack: bool,
}

fn yes() -> bool {
    true
}

/// `stream-events.test`'s parameters.
#[derive(Debug, Deserialize)]
pub(crate) struct TestParams {
    pub kind: Kind,
    #[serde(default)]
    pub platform: Option<Platform>,
    /// A display name (default "Test viewer").
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub amount: Option<Amount>,
    #[serde(default)]
    pub message: Option<String>,
}

/// A sensible amount for a test event of `kind`.
pub(crate) fn test_amount(kind: Kind) -> Option<Amount> {
    use Kind::*;
    Some(match kind {
        Cheer => Amount::Bits { bits: 100 },
        SuperChat | SuperSticker | Donation | Charity | Purchase => Amount::Money {
            micros: 5_000_000,
            currency: "USD".into(),
        },
        Gift | MemberGift => Amount::Subs {
            count: 5,
            tier: None,
        },
        Sub | Resub | Member | MemberMilestone => Amount::Subs {
            count: 1,
            tier: None,
        },
        Raid => Amount::Viewers { viewers: 42 },
        // A test hype train says its level, as a real one does (#546).
        HypeTrain => Amount::HypeTrain {
            level: 2,
            total: 1500,
            goal: Some(2000),
            ended: false,
        },
        Follow | Redemption => return None,
    })
}

/// The provider slot for a platform's events; `None` for `external`, which has none.
pub(crate) fn events_slot(p: Platform) -> Option<&'static str> {
    match p {
        Platform::Twitch => Some("events.twitch"),
        Platform::Youtube => Some("events.youtube"),
        Platform::External => None,
    }
}

fn platform_name(p: Platform) -> &'static str {
    match p {
        Platform::Twitch => "twitch",
        Platform::Youtube => "youtube",
        Platform::External => "external",
    }
}

fn refused(reason: &str) -> Value {
    json!({ "accepted": false, "reason": reason })
}

/// An event as a client sees it: any token but the API token gets the message only if it
/// asked.
pub(crate) fn event_json(e: &StreamEvent, role: &Role) -> Value {
    let mut v = serde_json::to_value(e).unwrap_or_default();
    if role.hides_messages()
        && let Some(o) = v.as_object_mut()
    {
        o.remove("message");
    }
    v
}

impl AppState {
    fn event_store(&self) -> Result<&SharedStore, ApiError> {
        self.stream_events
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no stream events"))
    }

    /// The totals, both leaderboards and the credits (`null` totals off air).
    fn totals_json(store: &Store) -> Value {
        let session = store.session();
        json!({
            "session": session.map(|s| s.id),
            "totals": session.map(|s| s.totals.clone()),
            "leaderboard": session.map(|s| s.leaderboard()).unwrap_or_default(),
            "all_time": store.all_time(),
            "credits": store.credits(),
        })
    }

    /// `GET /stream-events/totals`.
    pub(crate) fn stream_totals(&self) -> Reply {
        let store = self.event_store()?.lock().unwrap();
        Ok(Self::totals_json(&store))
    }

    /// `stream-events.get` / `GET /stream-events`.
    pub(crate) fn stream_events(&self, p: GetParams, role: &Role) -> Reply {
        let store = self.event_store()?.lock().unwrap();
        let limit = p.limit.unwrap_or(RECENT).min(MAX_LIMIT);
        let events: Vec<&StreamEvent> = store
            .session()
            .map(|s| {
                s.events
                    .iter()
                    .filter(|e| !e.hidden)
                    .filter(|e| p.since.is_none_or(|since| e.id > since))
                    .filter(|e| p.kinds.as_ref().is_none_or(|k| k.contains(&e.kind)))
                    .collect()
            })
            .unwrap_or_default();
        let skip = events.len().saturating_sub(limit);
        let mut v = Self::totals_json(&store);
        v["events"] = events[skip..].iter().map(|e| event_json(e, role)).collect();
        Ok(v)
    }

    /// What `hello` carries: the totals, the last [`RECENT`] events, and the alert queue's
    /// state (`alerts`, [`crate::alerts`]), and a credits cue sent moments ago (`credits_cue`,
    /// [`crate::credits`]).
    pub(crate) fn stream_snapshot(&self, role: &Role) -> Option<Value> {
        let mut v = self.stream_events(GetParams::default(), role).ok()?;
        v["alerts"] = self.alerts_state(role);
        if let Some(cue) = self.recent_credits_cue() {
            v["credits_cue"] = cue;
        }
        let logos = self.credit_logos();
        if !logos.is_empty() {
            v["credit_logos"] = Value::Array(logos);
        }
        v["plugins_on"] = Value::Array(self.plugins_on());
        Some(v)
    }

    /// `stream-events.ack`.
    pub(crate) fn stream_ack(&self, p: AckParams) -> Reply {
        let found = self
            .event_store()?
            .lock()
            .unwrap()
            .ack(p.id, p.ack)
            .map_err(store_error)?;
        if !found {
            return Err(ApiError::not_found(format!(
                "no event {} in this stream",
                p.id
            )));
        }
        let data = json!({ "id": p.id, "ack": p.ack });
        self.emit("stream.ack", data.clone());
        Ok(data)
    }

    /// `stream-events.test`.
    pub(crate) fn stream_test(&self, p: TestParams) -> Reply {
        let e = StreamEvent {
            id: 0,
            platform_id: None,
            at: castwright_core::stream_events::rfc3339(now_ms() / 1000),
            platform: p.platform.unwrap_or(Platform::External),
            kind: p.kind,
            user: User {
                display: p.user.unwrap_or_else(|| "Test viewer".into()),
                ..User::default()
            },
            amount: p.amount.or_else(|| test_amount(p.kind)),
            usd_cents: None,
            message: p.message,
            gifter_total: None,
            gifted: false,
            gift_platform_id: None,
            gift_of: None,
            reward: None,
            test: true,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
        };
        e.validate()
            .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
        self.record(e)
    }

    /// `POST /stream-events`: from outside the engine, so `external`, never a test, and
    /// checked first. A missing `at` is now.
    pub(crate) fn stream_ingest(&self, mut body: Value) -> Reply {
        let Some(o) = body.as_object_mut() else {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "an event is a JSON object",
            ));
        };
        o.entry("at")
            .or_insert_with(|| castwright_core::stream_events::rfc3339(now_ms() / 1000).into());
        o.insert("platform".into(), "external".into());
        let mut e: StreamEvent = serde_json::from_value(body)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        e.test = false;
        e.validate()
            .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
        self.record(e)
    }

    /// `stream-events.publish`, and `POST /stream-events` with a plugin's token: see the
    /// module docs. The API token keeps `POST /stream-events`'s behaviour (always
    /// `external`), answered in the publish shape.
    pub(crate) fn stream_publish(&self, mut body: Value, role: &Role) -> Reply {
        let Some(id) = role.owner() else {
            let r = self.stream_ingest(body)?;
            return Ok(match r.get("event") {
                Some(e) => json!({ "accepted": true, "id": e["id"] }),
                None => refused("duplicate"),
            });
        };
        let Some(o) = body.as_object_mut() else {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "an event is a JSON object",
            ));
        };
        o.entry("at")
            .or_insert_with(|| castwright_core::stream_events::rfc3339(now_ms() / 1000).into());
        let mut e: StreamEvent = serde_json::from_value(body)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        self.may_publish(role, e.platform, "`stream-events.publish`")?;
        if let Some(slot) = events_slot(e.platform)
            && !self.provides(id, slot)
        {
            self.count_drop(id);
            return Ok(refused("not-provider"));
        }
        e.id = 0;
        e.gift_of = None;
        e.ack = false;
        e.hidden = false;
        e.message_removed = false;
        e.test = false;
        e.validate()
            .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
        let r = self.record(e)?;
        Ok(match r.get("event") {
            Some(e) => json!({ "accepted": true, "id": e["id"] }),
            None => {
                self.count_drop(id);
                refused("duplicate")
            }
        })
    }

    /// `POST /stream-events`: the API token's old behaviour, or a plugin's publish.
    pub(crate) fn stream_post(&self, body: Value, role: &Role) -> Reply {
        if role.owner().is_none() {
            self.stream_ingest(body)
        } else {
            self.stream_publish(body, role)
        }
    }

    /// `stream-events.remove`: a moderator's removal from the platform's events provider.
    pub(crate) fn stream_remove(&self, p: Value, role: &Role) -> Reply {
        let r: Removal = serde_json::from_value(p)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        if let Some(id) = role.owner() {
            self.may_publish(role, r.platform, "`stream-events.remove`")?;
            if let Some(slot) = events_slot(r.platform)
                && !self.provides(id, slot)
            {
                self.count_drop(id);
                return Ok(refused("not-provider"));
            }
        }
        self.remove(&r)?;
        Ok(json!({ "accepted": true }))
    }

    /// A 403 unless `role` holds `events:publish:<platform>`.
    fn may_publish(&self, role: &Role, platform: Platform, what: &str) -> Result<(), ApiError> {
        let need = format!("events:publish:{}", platform_name(platform));
        if role.allow(&need) {
            Ok(())
        } else {
            Err(role.refusal(what, Some(&need)))
        }
    }

    /// Records `e` and tells everyone: `{"event": …}`, or `{"duplicate": true}` for a
    /// redelivery.
    pub(crate) fn record(&self, e: StreamEvent) -> Reply {
        self.record_with(e, true)
    }

    /// [`Self::record`], with or without its alert. Without, it's on the hit list and counted
    /// but never on the alert box (#434).
    pub(crate) fn record_with(&self, e: StreamEvent, alert: bool) -> Reply {
        let (recorded, recipients) = {
            let mut store = self.event_store()?.lock().unwrap();
            let recorded = store.record(e).map_err(store_error)?;
            // A new gift's recipients so far are the ones that came before it.
            let recipients = match (&recorded, store.session()) {
                (Recorded::New(e), Some(s)) if e.kind.is_gift() => s.recipients(e.id),
                _ => Vec::new(),
            };
            (recorded, recipients)
        };
        match recorded {
            Recorded::Duplicate => Ok(json!({ "duplicate": true })),
            Recorded::New(e) => {
                self.emit("stream.event", event_json(&e, &Role::admin()));
                if !recipients.is_empty() {
                    self.emit(
                        "stream.linked",
                        json!({ "gift": e.id, "recipients": recipients }),
                    );
                }
                if e.test {
                    self.goals_test(&e);
                } else {
                    self.totals_changed();
                    // Its viewer points bonus, once (#684).
                    self.points_event(&e);
                }
                if alert {
                    self.alert_event(&e);
                    self.event_actions(&e);
                }
                Ok(json!({ "event": event_json(&e, &Role::admin()) }))
            }
        }
    }

    /// Applies a moderator's removal and tells everyone (`stream.removed`), unless it changed
    /// nothing. Returns what changed.
    pub(crate) fn remove(&self, r: &Removal) -> Reply {
        let removed = self
            .event_store()?
            .lock()
            .unwrap()
            .remove(r)
            .map_err(store_error)?;
        let data = serde_json::to_value(&removed).unwrap_or_default();
        if !removed.is_empty() {
            self.emit("stream.removed", data.clone());
        }
        self.alerts_removed(&removed);
        if !removed.hidden.is_empty() {
            self.totals_changed();
        }
        Ok(data)
    }

    /// Opens the session at go-live, and closes it at an end that ends the broadcast.
    pub(crate) fn stream_live_changed(&self, live: bool, end_broadcast: bool) {
        // Going live stops a clip cut at once: the stream's encode comes first (#687).
        if live {
            self.clips_going_live();
            // Uploads give the stream the upload bandwidth (#858).
            self.uploads_going_live();
        }
        let Some(store) = &self.stream_events else {
            return;
        };
        // The stream that ends here, for its clips once its events are closed.
        let mut ended = None;
        let r = {
            let mut store = store.lock().unwrap();
            if live {
                let opened = store.open_session(now_ms()).map(|s| s.id);
                if let Ok(id) = opened {
                    self.recap_live(id);
                }
                opened.map(|_| ())
            } else if end_broadcast {
                // The recap and the goals take this stream while its events are still open,
                // the recap first so it sees the goals as they ended.
                ended = store.session().map(|s| s.id);
                self.recap_end(&store);
                self.goals_end_of_stream(&store);
                store.close_session(now_ms()).map(|_| ())
            } else {
                if let Some(s) = store.session() {
                    self.recap_off(s.id);
                }
                return;
            }
        };
        if let Err(e) = r {
            // The stream itself is fine; only its event log isn't.
            self.emit("stream.error", json!({ "error": e.to_string() }));
        }
        self.totals_changed();
        // Clips around the stream's markers (#687), in the background.
        if let Some(stream) = ended {
            self.clips_after_stream(stream);
            // The recording to YouTube, SoundCloud and Mixcloud (#858).
            self.uploads_after_stream(stream);
        }
    }

    /// `stream.totals` now, or once [`TOTALS_EVERY`] has passed since the last one.
    pub(crate) fn totals_changed(&self) {
        let wait = {
            let mut t = self.totals_throttle.lock().unwrap();
            if t.pending {
                return;
            }
            let wait = t.last.map_or(Duration::ZERO, |last| {
                TOTALS_EVERY.saturating_sub(last.elapsed())
            });
            if wait.is_zero() {
                t.last = Some(Instant::now());
            } else {
                t.pending = true;
            }
            wait
        };
        if wait.is_zero() {
            self.send_totals();
            return;
        }
        let s = self.clone();
        let later = async move {
            tokio::time::sleep(wait).await;
            {
                let mut t = s.totals_throttle.lock().unwrap();
                t.pending = false;
                t.last = Some(Instant::now());
            }
            s.send_totals();
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(later);
            }
            // No runtime (a blocking caller): send it now rather than never.
            Err(_) => {
                let mut t = self.totals_throttle.lock().unwrap();
                t.pending = false;
                t.last = Some(Instant::now());
                drop(t);
                self.send_totals();
            }
        }
    }

    /// `stream.totals`, and the `session.*` data keys to match.
    pub(crate) fn send_totals(&self) {
        let Some(store) = &self.stream_events else {
            return;
        };
        let (v, counts) = {
            let store = store.lock().unwrap();
            let counts = store.session().map(|s| s.totals.session_counts());
            (Self::totals_json(&store), counts)
        };
        if let (Some(data), Some(counts)) = (&self.data, counts) {
            for (key, n) in counts {
                // A valid key and a small value: this can't fail.
                let _ = data.set(key, n.into(), "stream-events");
            }
        }
        self.emit("stream.totals", v);
        self.goals_changed(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Let anything due now run, then note when (ms after `t0`) each `stream.totals` went out.
    async fn settle(
        rx: &mut tokio::sync::broadcast::Receiver<crate::Event>,
        t0: Instant,
        sent: &mut Vec<u128>,
    ) {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        while let Ok(e) = rx.try_recv() {
            if e.event == "stream.totals" {
                sent.push(t0.elapsed().as_millis());
            }
        }
    }

    /// The throttle on a paused clock (#556): ten changes 50 ms apart send `stream.totals`
    /// at once, then once per 250 ms window, and a trailing one after the last change. Only
    /// the test moves the clock, so the count is exact however slow the runner is.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_sends_totals_at_once_then_once_per_window() {
        let dir = std::env::temp_dir().join(format!("cw-api-throttle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api = crate::Api::new(
            Arc::new(|| json!({"units": {}})),
            crate::Controls {
                stream_events: Some(Arc::new(Mutex::new(Store::open(&dir).unwrap()))),
                ..crate::Controls::default()
            },
        );
        let mut rx = api.state.events.subscribe();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        for _ in 0..10 {
            api.state.totals_changed();
            settle(&mut rx, t0, &mut sent).await;
            tokio::time::advance(Duration::from_millis(50)).await;
            settle(&mut rx, t0, &mut sent).await;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        settle(&mut rx, t0, &mut sent).await;
        assert_eq!(sent, [0, 250, 500], "ms after the first change");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

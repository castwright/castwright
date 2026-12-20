// SPDX-License-Identifier: AGPL-3.0-or-later
//! YouTube counts (Phase 2d, #220): concurrent viewers and subscribers, as the data channel's
//! `viewers.youtube` and `subs.youtube` (#215), plus `viewers.total` across platforms.
//!
//! - **Viewers:** `videos.list?part=liveStreamingDetails` for the broadcast every 60 s, while
//!   live. Before the broadcast is on air, while YouTube hides the count, and once it ends,
//!   `viewers.youtube` is `null`, never 0. Once it ends the reader stops asking.
//! - **Subscribers:** `channels.list?part=statistics&mine=true` every 5 min. YouTube rounds the
//!   count to 3 significant figures, so `subs.youtube` is `{value, rounded: true}` and an
//!   overlay can say "1.2K". A hidden count is `null`.
//! - **New subscribers (#546):** `subscriptions.list?myRecentSubscribers=true` every 60 s,
//!   while live, when the engine gives the reader somewhere to send them. The first read only
//!   notes who's there, except anyone who subscribed after the reader started; after that each
//!   new subscriber is a `youtube` `follow` event — free, like a Twitch follow, so it fills no
//!   paid-sub goal — which the alert box words as "subscribed". A channel shows once per
//!   go-live, so toggling the button doesn't put a name on stream every minute. YouTube lists
//!   only public subscriptions, so a viewer who keeps theirs private never shows.
//! - **Total:** [`keep_viewers_total`] sets `viewers.total` to the sum of the platform counts
//!   that aren't `null`; with none, it's `null` too. A missing part is left out, not counted 0.
//!
//! Each read is 1 unit, so about 72 an hour, or 132 with new subscribers. Every one goes through [`crate::youtube::Api`],
//! which counts it in the day's [`Ledger`] (#219). At the ledger's 90 % cut the reader stops
//! asking (viewers go `null`, since the last number can't be vouched for) and looks again each
//! minute, so the day turning over picks it back up. A `quotaExceeded` from YouTube pauses it
//! the same way.
//!
//! The reader runs on a thread of its own, from going live until going off air, and restarts
//! itself after a panic. The log has counts and errors only: no token, no payload.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use std::collections::HashSet;

use castwright_core::data::DataStore;
use castwright_core::stream_events::{
    Kind, MAX_NAME, MAX_PLATFORM_ID, Platform, StreamEvent, User, keys, parse_rfc3339, rfc3339,
};
use serde_json::{Value, json};

use crate::youtube::{LiveViewers, Subscriber};
use crate::youtube_chat::{Connect, Ledger, Nap, OpenError, SignIns, Sink, nap, signed_in, sleep};

/// Who the data channel says set the YouTube counts.
pub const BY: &str = "youtube";
/// Who it says set `viewers.total`.
pub const BY_TOTAL: &str = "engine";

/// What one read costs.
const READ_COST: u64 = 1;

/// Timings. The defaults are #220's; tests shorten them.
#[derive(Debug, Clone)]
pub struct Config {
    /// How often to read the broadcast's viewers.
    pub viewers_every: Duration,
    /// How often to read the subscriber count.
    pub subs_every: Duration,
    /// How often to look for new subscribers (only with somewhere to send them).
    pub new_subs_every: Duration,
    /// How often to look again while the quota is cut.
    pub quota_wait: Duration,
    /// After a failed read or sign-in: the first wait, doubling up to `retry_max`.
    pub retry: Duration,
    pub retry_max: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            viewers_every: Duration::from_secs(60),
            subs_every: Duration::from_secs(300),
            new_subs_every: Duration::from_secs(60),
            quota_wait: Duration::from_secs(60),
            retry: Duration::from_secs(5),
            retry_max: Duration::from_secs(60),
        }
    }
}

/// What `/live` shows of the reader, under `youtube_counts`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Status {
    /// `connecting`, `waiting` (not on air yet), `live`, `ended`, `paused` (quota), `error`
    /// or `stopped`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub viewers: Option<u64>,
    /// As YouTube gives it: rounded to 3 significant figures.
    pub subs: Option<u64>,
    /// Reads made.
    pub reads: u64,
    /// Reads that failed.
    pub errors: u64,
    /// New subscribers sent on as events.
    pub new_subs: u64,
    pub restarts: u32,
}

struct Shared {
    status: Mutex<Status>,
    stop: AtomicBool,
    /// Held for every write to the data channel, so nothing is written after [`Reader::stop`].
    writes: Mutex<()>,
    data: Arc<DataStore>,
    /// Bumps on each new YouTube sign-in (#272): sign in again and read everything at once.
    sign_ins: Option<SignIns>,
    /// Where new subscribers go (the engine's stream events); `None` reads none.
    new_subs: Option<Sink>,
    /// Who's been seen, kept across a restart of the reader's loop.
    seen_subs: Mutex<NewSubs>,
}

impl Shared {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }

    /// Write `key` unless the reader has been stopped.
    fn write(&self, key: &str, value: Value) {
        let _g = self.writes.lock().unwrap();
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.data.set(key, value, BY) {
            tracing::debug!(key, "count not written: {e:?}");
        }
    }

    fn viewers(&self, n: Option<u64>) {
        self.set(|s| s.viewers = n);
        self.write(keys::VIEWERS_YOUTUBE, n.map_or(Value::Null, Value::from));
    }

    /// An error for whoever's at the desk; logged only when it's new.
    fn error(&self, e: String) {
        let mut fresh = false;
        self.set(|s| {
            s.errors += 1;
            fresh = s.message.as_deref() != Some(e.as_str());
            s.state = "error";
            s.message = Some(e.clone());
        });
        if fresh {
            tracing::warn!("YouTube counts: {e}");
        }
    }
}

/// A running reader. Stops when dropped or [`Reader::stop`]ped; `viewers.youtube` goes `null`.
pub struct Reader {
    shared: Arc<Shared>,
    ledger: Arc<Ledger>,
}

impl Reader {
    /// Start reading the counts for broadcast `broadcast` on a thread of its own.
    pub fn spawn(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        data: Arc<DataStore>,
        cfg: Config,
    ) -> Self {
        Self::spawn_with_sign_ins(broadcast, connect, ledger, data, cfg, None)
    }

    /// [`Self::spawn`], signing in again and reading everything as soon as `sign_ins` bumps.
    pub fn spawn_with_sign_ins(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        data: Arc<DataStore>,
        cfg: Config,
        sign_ins: Option<SignIns>,
    ) -> Self {
        Self::spawn_with(broadcast, connect, ledger, data, cfg, sign_ins, None)
    }

    /// [`Self::spawn_with_sign_ins`], sending each new subscriber to `new_subs` as a `sub`
    /// event (#546).
    pub fn spawn_with(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        data: Arc<DataStore>,
        cfg: Config,
        sign_ins: Option<SignIns>,
        new_subs: Option<Sink>,
    ) -> Self {
        let shared = Arc::new(Shared {
            status: Mutex::new(Status {
                state: "connecting",
                ..Status::default()
            }),
            stop: AtomicBool::new(false),
            writes: Mutex::new(()),
            data,
            sign_ins,
            new_subs,
            seen_subs: Mutex::new(NewSubs {
                seen: None,
                channels: HashSet::new(),
                since: i64::try_from(unix_now()).unwrap_or(i64::MAX),
            }),
        });
        let (s, l) = (shared.clone(), ledger.clone());
        std::thread::Builder::new()
            .name("youtube-counts".into())
            .spawn(move || supervise(&broadcast, &connect, &l, &cfg, &s))
            .expect("spawn the YouTube counts reader");
        Self { shared, ledger }
    }

    /// Stop reading: `viewers.youtube` goes `null` now, and the reader writes nothing more.
    /// `subs.youtube` keeps its last value.
    pub fn stop(&self) {
        let _g = self.shared.writes.lock().unwrap();
        if self.shared.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.shared.data.set(keys::VIEWERS_YOUTUBE, Value::Null, BY);
        self.shared.set(|s| {
            s.state = "stopped";
            s.viewers = None;
            s.message = None;
        });
    }

    pub fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        let mut v = serde_json::to_value(self.status()).unwrap_or_default();
        v["quota"] = self.ledger.status();
        v
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn supervise(broadcast: &str, connect: &Connect, ledger: &Ledger, cfg: &Config, shared: &Shared) {
    let mut wait = cfg.retry;
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(broadcast, connect, ledger, cfg, shared)
        }));
        if r.is_ok() || shared.stop.load(Ordering::SeqCst) {
            return;
        }
        tracing::warn!("the YouTube counts reader crashed; restarting");
        shared.set(|s| {
            s.state = "error";
            s.message = Some("the counts reader crashed; restarting".into());
            s.restarts += 1;
        });
        if !sleep(wait, &shared.stop) {
            return;
        }
        wait = (wait * 2).min(cfg.retry_max);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Read {
    Viewers,
    Subs,
    NewSubs,
}

/// What a read found.
enum Got {
    Viewers(LiveViewers),
    Subs(Option<u64>),
    NewSubs(Vec<Subscriber>),
}

/// Who's been seen subscribed, so each new one is sent once.
struct NewSubs {
    /// Subscription ids already seen; `None` until the first read.
    seen: Option<HashSet<String>>,
    /// Channels already counted: a resubscribe is a new subscription id, but not a new alert.
    channels: HashSet<String>,
    /// When the reader started: someone who subscribed after this is new even on the first
    /// read.
    since: i64,
}

impl NewSubs {
    /// The subscribers in `list` not seen before, oldest first. The first read only notes
    /// who's there, apart from anyone who subscribed after the reader started.
    fn fresh(&mut self, list: Vec<Subscriber>) -> Vec<Subscriber> {
        let first = self.seen.is_none();
        let seen = self.seen.get_or_insert_with(HashSet::new);
        let since = self.since;
        let mut out = Vec::new();
        // YouTube lists the newest first: go oldest first, so the alerts come in order.
        for s in list.into_iter().rev() {
            if !seen.insert(s.id.clone()) {
                continue;
            }
            let new = !first
                || s.at
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .is_some_and(|at| at >= since);
            // Everyone there at the first read counts as seen too, so their resubscribe
            // later on is no alert either.
            let channel = s.channel.clone().unwrap_or_else(|| s.id.clone());
            if self.channels.insert(channel) && new {
                out.push(s);
            }
        }
        out
    }
}

/// A new subscriber as a stream event.
pub fn subscriber_event(s: &Subscriber, now: u64) -> StreamEvent {
    let clip = |s: &str, max: usize| s.chars().take(max).collect::<String>();
    StreamEvent {
        id: 0,
        platform_id: Some(clip(&format!("yt-sub:{}", s.id), MAX_PLATFORM_ID)),
        at: s
            .at
            .clone()
            .filter(|a| parse_rfc3339(a).is_some())
            .unwrap_or_else(|| rfc3339(now)),
        platform: Platform::Youtube,
        kind: Kind::Follow,
        user: User {
            id: s.channel.as_deref().map(|c| clip(c, MAX_NAME)),
            login: None,
            display: clip(&s.name, MAX_NAME),
            anonymous: false,
        },
        amount: None,
        usd_cents: None,
        message: None,
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        reward: None,
        test: false,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn run(broadcast: &str, connect: &Connect, ledger: &Ledger, cfg: &Config, shared: &Shared) {
    let stop = &shared.stop;
    let backoff = |failures: u32| {
        (cfg.retry * 2u32.saturating_pow(failures.saturating_sub(1).min(16))).min(cfg.retry_max)
    };
    let mut failures = 0u32;
    let mut api = None;
    let mut warned = false;
    let start = Instant::now();
    let (mut next_viewers, mut next_subs) = (Some(start), start);
    // New subscribers only with somewhere to send them. Their failures back off on their own,
    // so a viewers read that works doesn't reset a failing new-subscribers read to 5 s.
    let mut next_new = shared.new_subs.as_ref().map(|_| start);
    let mut new_failures = 0u32;
    let mut sign_ins = shared.sign_ins.clone();
    let mut renew = false;

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // A new sign-in: sign in with it and read everything now.
        if std::mem::take(&mut renew) || signed_in(&mut sign_ins) {
            tracing::info!("new YouTube sign-in; reading the YouTube counts again");
            api = None;
            failures = 0;
            let now = Instant::now();
            next_viewers = next_viewers.map(|_| now);
            next_subs = now;
            next_new = next_new.map(|_| now);
        }
        // Sign in (again).
        let a = match &api {
            Some(a) => a,
            None => match connect() {
                Ok(a) => api.insert(a),
                Err(e) => {
                    failures += 1;
                    shared.error(e);
                    match nap(backoff(failures), stop, &mut sign_ins) {
                        Nap::Stopped => return,
                        Nap::SignedIn => renew = true,
                        Nap::Slept => {}
                    }
                    continue;
                }
            },
        };

        let now = Instant::now();
        let due = if next_viewers.is_some_and(|t| t <= now) {
            Some(Read::Viewers)
        } else if next_subs <= now {
            Some(Read::Subs)
        } else if next_new.is_some_and(|t| t <= now) {
            Some(Read::NewSubs)
        } else {
            None
        };
        let Some(read) = due else {
            let until = [next_viewers, next_new]
                .into_iter()
                .flatten()
                .fold(next_subs, Instant::min);
            match nap(until.saturating_duration_since(now), stop, &mut sign_ins) {
                Nap::Stopped => return,
                Nap::SignedIn => renew = true,
                Nap::Slept => {}
            }
            continue;
        };

        // Under the cut, or nothing.
        if !ledger.allows(READ_COST) {
            pause(
                shared,
                "90 % of today's YouTube quota is used; counts wait for tomorrow",
            );
            match nap(cfg.quota_wait, stop, &mut sign_ins) {
                Nap::Stopped => return,
                Nap::SignedIn => renew = true,
                Nap::Slept => {}
            }
            continue;
        }

        shared.set(|s| s.reads += 1);
        let result = match read {
            Read::Viewers => a.live_viewers(broadcast).map(Got::Viewers),
            Read::Subs => a.subscribers().map(Got::Subs),
            Read::NewSubs => a.recent_subscribers().map(Got::NewSubs),
        };
        let now = Instant::now();
        match result {
            Ok(Got::Viewers(v)) => {
                failures = 0;
                next_viewers = (v != LiveViewers::Ended).then(|| now + cfg.viewers_every);
                viewers(shared, v);
            }
            Ok(Got::Subs(subs)) => {
                failures = 0;
                next_subs = now + cfg.subs_every;
                shared.set(|s| {
                    if s.subs != subs {
                        tracing::debug!(subs = ?subs, "YouTube subscribers");
                    }
                    s.subs = subs;
                    if s.state == "error" || s.state == "paused" {
                        s.state = "live";
                        s.message = None;
                    }
                });
                shared.write(
                    keys::SUBS_YOUTUBE,
                    subs.map_or(Value::Null, |n| json!({ "value": n, "rounded": true })),
                );
            }
            Ok(Got::NewSubs(list)) => {
                new_failures = 0;
                next_new = Some(now + cfg.new_subs_every);
                let fresh = shared.seen_subs.lock().unwrap().fresh(list);
                if let Some(sink) = &shared.new_subs {
                    let at = unix_now();
                    for s in &fresh {
                        if shared.stop.load(Ordering::SeqCst) {
                            return;
                        }
                        match sink(subscriber_event(s, at)) {
                            Ok(true) => shared.set(|st| st.new_subs += 1),
                            Ok(false) => {}
                            Err(e) => tracing::debug!("new YouTube subscriber not kept: {e}"),
                        }
                    }
                }
                if !fresh.is_empty() {
                    tracing::debug!(n = fresh.len(), "new YouTube subscribers");
                }
            }
            Err(OpenError::Unauthorized) => {
                // Sign in again before the next read.
                api = None;
                failures += 1;
                shared.error("YouTube refused the sign-in; signing in again".into());
                if failures > 1 {
                    match nap(backoff(failures), stop, &mut sign_ins) {
                        Nap::Stopped => return,
                        Nap::SignedIn => renew = true,
                        Nap::Slept => {}
                    }
                }
                continue;
            }
            Err(OpenError::Quota) => {
                pause(shared, "YouTube says the quota is used up");
                match nap(cfg.quota_wait, stop, &mut sign_ins) {
                    Nap::Stopped => return,
                    Nap::SignedIn => renew = true,
                    Nap::Slept => {}
                }
                continue;
            }
            Err(e) => {
                let e = match e {
                    OpenError::Other(e) => e,
                    _ => "YouTube counts: the read failed".into(),
                };
                shared.error(e);
                match read {
                    Read::Viewers => {
                        failures += 1;
                        next_viewers = next_viewers.map(|_| now + backoff(failures));
                    }
                    Read::Subs => {
                        failures += 1;
                        next_subs = now + backoff(failures);
                    }
                    // Never sooner than its own cadence: a failing read costs no more quota
                    // than a working one.
                    Read::NewSubs => {
                        new_failures += 1;
                        next_new = Some(now + backoff(new_failures).max(cfg.new_subs_every));
                    }
                }
            }
        }
        if ledger.warning() && !std::mem::replace(&mut warned, true) {
            tracing::warn!(
                used = ledger.used(),
                "youtube: over 70 % of today's quota is used"
            );
        }
    }
}

/// The quota is cut: say so, and stop showing a viewer count no one can vouch for.
fn pause(shared: &Shared, why: &str) {
    let fresh = shared.status.lock().unwrap().state != "paused";
    if fresh {
        tracing::warn!("YouTube counts paused: {why}");
    }
    shared.set(|s| {
        s.state = "paused";
        s.message = Some(why.into());
    });
    shared.viewers(None);
}

/// One viewers read into the status and the data channel.
fn viewers(shared: &Shared, v: LiveViewers) {
    let (state, n, message) = match v {
        LiveViewers::Live(n) => ("live", Some(n), None),
        LiveViewers::Hidden => (
            "live",
            None,
            Some("YouTube gives no viewer count for this broadcast".to_string()),
        ),
        LiveViewers::NotStarted => ("waiting", None, None),
        LiveViewers::Ended => ("ended", None, None),
    };
    let was = shared.status.lock().unwrap().state;
    if was != state {
        tracing::info!(viewers = ?n, "YouTube broadcast is {state}");
    }
    shared.set(|s| {
        s.state = state;
        s.message = message;
    });
    shared.viewers(n);
}

// ---------- viewers.total ----------

/// `viewers.total` from what's in the data channel now: the sum of the platform counts that
/// are numbers, or `null` when none is.
pub fn viewers_total(data: &DataStore) -> Value {
    let parts: Vec<u64> = [keys::VIEWERS_TWITCH, keys::VIEWERS_YOUTUBE]
        .iter()
        .filter_map(|k| data.get(k).and_then(|e| e.value.as_u64()))
        .collect();
    if parts.is_empty() {
        Value::Null
    } else {
        Value::from(parts.iter().sum::<u64>())
    }
}

/// Keep `viewers.total` in step with `viewers.twitch` and `viewers.youtube`, whoever sets them.
/// Returns the listener's id.
pub fn keep_viewers_total(data: &Arc<DataStore>) -> u64 {
    let weak = Arc::downgrade(data);
    // Two platforms' readers may set their counts at once: one total at a time, so the last
    // one written sees both.
    let one = Mutex::new(());
    data.subscribe(move |key, _| {
        if key != keys::VIEWERS_TWITCH && key != keys::VIEWERS_YOUTUBE {
            return;
        }
        let Some(d) = weak.upgrade() else { return };
        let _g = one.lock().unwrap();
        if let Err(e) = d.set(keys::VIEWERS_TOTAL, viewers_total(&d), BY_TOTAL) {
            tracing::debug!("viewers.total not written: {e:?}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_total_leaves_out_null_parts() {
        let data = Arc::new(DataStore::default());
        keep_viewers_total(&data);
        let total = || data.get(keys::VIEWERS_TOTAL).map(|e| e.value);
        assert_eq!(total(), None);

        data.set(keys::VIEWERS_TWITCH, json!(40), "twitch").unwrap();
        assert_eq!(total(), Some(json!(40)));
        data.set(keys::VIEWERS_YOUTUBE, json!(2), "youtube")
            .unwrap();
        assert_eq!(total(), Some(json!(42)));
        // YouTube's broadcast ends: its part is left out, not counted as 0 or kept.
        data.set(keys::VIEWERS_YOUTUBE, Value::Null, "youtube")
            .unwrap();
        assert_eq!(total(), Some(json!(40)));
        data.set(keys::VIEWERS_TWITCH, Value::Null, "twitch")
            .unwrap();
        assert_eq!(total(), Some(Value::Null));
        assert_eq!(data.get(keys::VIEWERS_TOTAL).unwrap().by, BY_TOTAL);
    }

    #[test]
    fn viewers_are_read_from_live_streaming_details() {
        let v = |d: Value| {
            LiveViewers::from_videos(&json!({ "items": [{ "liveStreamingDetails": d }] }))
        };
        assert_eq!(
            v(json!({ "actualStartTime": "2026-12-06T20:00:00Z", "concurrentViewers": "123" })),
            LiveViewers::Live(123)
        );
        assert_eq!(
            v(json!({ "actualStartTime": "2026-12-06T20:00:00Z" })),
            LiveViewers::Hidden
        );
        assert_eq!(
            v(json!({ "scheduledStartTime": "2026-12-06T20:00:00Z" })),
            LiveViewers::NotStarted
        );
        assert_eq!(
            v(
                json!({ "actualStartTime": "2026-12-06T20:00:00Z", "actualEndTime": "2026-12-06T22:00:00Z" })
            ),
            LiveViewers::Ended
        );
        assert_eq!(
            LiveViewers::from_videos(&json!({ "items": [] })),
            LiveViewers::Ended
        );
    }
}

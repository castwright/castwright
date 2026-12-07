// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch counts (Phase 2d, #218): viewers, subscribers and followers, as the data channel's
//! `viewers.twitch`, `subs.twitch` and `followers.twitch` (#215).
//!
//! - **Viewers:** Get Streams `viewer_count` every 30 s (Twitch updates it about once a
//!   minute). Offline, `viewers.twitch` is `null`, never 0: a zero would be made up. It's also
//!   `null` while the sign-in is refused, since the last number can't be vouched for.
//! - **Subscribers:** Get Broadcaster Subscriptions `total` every 5 min, and right after a sub,
//!   resub or gift arrives from EventSub. `points` goes to `status` only.
//! - **Followers:** Get Channel Followers `total` every 5 min, plus one for each follow event
//!   in between.
//! - When EventSub opens a new socket ([`crate::eventsub::EventSub::sessions`]), whatever
//!   happened while it was down is unknown, so everything is read again.
//!
//! That's about 2 points a minute out of a Helix bucket whose size Twitch doesn't document
//! (R19, #213), so the reader watches the bucket instead: a 429 or `Ratelimit-Remaining: 0`
//! pauses every read until `Ratelimit-Reset` (or a backoff of 2 s doubling to a minute, if
//! Twitch doesn't say). A refused sign-in (401) shows in `status` as "sign in again", and is
//! tried again every minute in case someone did.
//!
//! It runs as its own supervised task; the Helix calls go to the blocking pool. The log has
//! counts and errors, nothing else: no token, no payload, no viewer's name.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use castwright_core::data::DataStore;
use castwright_core::stream_events::{Kind, Platform, StreamEvent, keys};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::twitch::{HelixError, Reply};

/// Who the data channel says set the counts.
pub const BY: &str = "twitch";

/// What the counts reader needs from the Twitch sign-in. The engine's is
/// [`crate::stream_info::Platforms`]; tests point one at a fake Helix.
pub trait Helix: Send + Sync + 'static {
    /// Whether there's a sign-in to read with: `Err` says why not. Blocks.
    fn ready(&self) -> Result<(), String>;
    /// The signed-in channel's user id. Blocks.
    fn broadcaster(&self) -> Result<String, HelixError>;
    /// One Helix read. Blocks.
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply, HelixError>;
    /// Bumps on each new sign-in (#270): everything is read again for whoever signed in.
    fn sign_ins(&self) -> Option<watch::Receiver<u64>> {
        None
    }
}

impl Helix for crate::stream_info::Platforms {
    fn ready(&self) -> Result<(), String> {
        match crate::twitch::stored_client_id() {
            Some(_) => Ok(()),
            None => Err("not signed in to Twitch (`castwright-engine twitch-login`)".into()),
        }
    }

    fn broadcaster(&self) -> Result<String, HelixError> {
        self.twitch_broadcaster().map_err(|e| {
            if e.contains("401") || e.contains("twitch-login") {
                HelixError::Unauthorized(e)
            } else {
                HelixError::Other(e)
            }
        })
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply, HelixError> {
        self.twitch_helix_get(path, query)
    }

    fn sign_ins(&self) -> Option<watch::Receiver<u64>> {
        Some(crate::stream_info::Platforms::sign_ins(self))
    }
}

/// Timings. The defaults are #218's; tests shorten them.
#[derive(Debug, Clone)]
pub struct Config {
    /// How often to read Get Streams.
    pub viewers_every: Duration,
    /// How often to read the subscriber and follower totals.
    pub totals_every: Duration,
    /// How often to look again while not signed in, or while the sign-in is refused.
    pub wait_ready: Duration,
    /// First pause after a 429 that doesn't say when the bucket refills; it doubles up to
    /// `backoff_max`, which also caps a refill time Twitch does give.
    pub backoff: Duration,
    pub backoff_max: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            viewers_every: Duration::from_secs(30),
            totals_every: Duration::from_secs(300),
            wait_ready: Duration::from_secs(60),
            backoff: Duration::from_secs(2),
            backoff_max: Duration::from_secs(60),
        }
    }
}

/// What `status` says about the counts, under `platforms.twitch.counts`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    /// `starting`, `waiting` (not signed in), `signed_out` (Twitch refused the sign-in),
    /// `backing_off` (rate limited), `live` or `offline`.
    pub state: &'static str,
    /// Why it's waiting, signed out or backing off, or the last error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub viewers: Option<u64>,
    pub subs: Option<u64>,
    /// Subscriber points (a tier 2 sub counts 2, tier 3 counts 6).
    pub points: Option<u64>,
    pub followers: Option<u64>,
    /// Helix reads made.
    pub reads: u64,
    /// Reads that failed.
    pub errors: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
}

/// The reader's handle: its status, and where stream events go.
#[derive(Clone)]
pub struct TwitchCounts {
    status: Arc<Mutex<Status>>,
    tx: mpsc::UnboundedSender<Kind>,
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Kind>>>,
}

impl Default for TwitchCounts {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitchCounts {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            status: Arc::new(Mutex::new(Status {
                state: "starting",
                ..Status::default()
            })),
            tx,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        serde_json::to_value(self.status()).unwrap_or(Value::Null)
    }

    /// Tell the reader about a stream event: a follow adds one to the followers, a sub, resub
    /// or gift reads the subscribers again. Never blocks.
    pub fn on_event(&self, e: &StreamEvent) {
        if e.platform == Platform::Twitch && !e.test {
            let _ = self.tx.send(e.kind);
        }
    }

    /// Runs the reader until the runtime stops. `sessions` is EventSub's socket counter, if
    /// it runs: each tick reads everything again.
    pub fn spawn(
        &self,
        cfg: Config,
        helix: Arc<dyn Helix>,
        data: Arc<DataStore>,
        sessions: Option<watch::Receiver<u64>>,
    ) -> tokio::task::JoinHandle<()> {
        let ctx = Arc::new(Ctx {
            cfg,
            helix,
            data,
            status: self.status.clone(),
            rx: self.rx.clone(),
            sessions,
        });
        tokio::spawn(supervise(ctx))
    }
}

struct Ctx {
    cfg: Config,
    helix: Arc<dyn Helix>,
    data: Arc<DataStore>,
    status: Arc<Mutex<Status>>,
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Kind>>>,
    sessions: Option<watch::Receiver<u64>>,
}

impl Ctx {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }

    fn write(&self, key: &str, value: Value) {
        if let Err(e) = self.data.set(key, value, BY) {
            debug!(key, "count not written: {e:?}");
        }
    }

    /// An error for whoever's at the desk; logged only when it's new, so a dead network
    /// doesn't fill the log every 30 s.
    fn error(&self, what: &str, e: String) {
        let mut fresh = false;
        self.set(|s| {
            s.errors += 1;
            fresh = s.message.as_deref() != Some(e.as_str());
            s.message = Some(e.clone());
        });
        if fresh {
            warn!(what, "Twitch counts: {e}");
        }
    }
}

/// Keeps the reader going: a panic is caught and it starts again after a pause.
async fn supervise(ctx: Arc<Ctx>) {
    loop {
        match tokio::spawn(run(ctx.clone())).await {
            Ok(()) => return,
            Err(e) if e.is_panic() => {
                warn!("the Twitch counts reader crashed; starting it again");
                ctx.set(|s| s.message = Some("the counts reader crashed".into()));
            }
            Err(_) => return,
        }
        tokio::time::sleep(ctx.cfg.backoff).await;
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, HelixError> + Send + 'static,
) -> Result<T, HelixError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(HelixError::Other(format!("the Twitch call crashed: {e}"))))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Read {
    Viewers,
    Subs,
    Followers,
}

/// When each read is next due, and a pause (rate limit, refused sign-in) none may cut short.
struct Due {
    viewers: Instant,
    subs: Instant,
    followers: Instant,
    hold: Instant,
}

impl Due {
    fn all(at: Instant) -> Self {
        Self {
            viewers: at,
            subs: at,
            followers: at,
            hold: at,
        }
    }

    fn next(&self) -> Instant {
        self.viewers
            .min(self.subs)
            .min(self.followers)
            .max(self.hold)
    }

    /// Whether `r` may be read at `now`.
    fn ready(&mut self, r: Read, now: Instant) -> bool {
        now >= self.hold && *self.get(r) <= now
    }

    fn get(&mut self, r: Read) -> &mut Instant {
        match r {
            Read::Viewers => &mut self.viewers,
            Read::Subs => &mut self.subs,
            Read::Followers => &mut self.followers,
        }
    }

    /// Nothing before `at`.
    fn hold(&mut self, at: Instant) {
        self.hold = self.hold.max(at);
    }
}

/// The next tick of `sessions`, or never.
async fn session_tick(sessions: &mut Option<watch::Receiver<u64>>) {
    match sessions {
        Some(rx) => {
            if rx.changed().await.is_err() {
                *sessions = None;
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending().await,
    }
}

/// The next stream event's kind, or never once every sender is gone.
async fn next_kind(rx: &mut mpsc::UnboundedReceiver<Kind>, open: &mut bool) -> Kind {
    if *open && let Some(k) = rx.recv().await {
        return k;
    }
    *open = false;
    std::future::pending().await
}

async fn run(ctx: Arc<Ctx>) {
    let cfg = ctx.cfg.clone();
    let mut rx = ctx.rx.lock().await;
    let mut events_open = true;
    let mut sessions = ctx.sessions.clone();
    if let Some(s) = sessions.as_mut() {
        s.borrow_and_update();
    }
    let mut sign_ins = ctx.helix.sign_ins();
    if let Some(r) = sign_ins.as_mut() {
        r.borrow_and_update();
    }
    let mut broadcaster: Option<String> = None;
    let mut due = Due::all(Instant::now());
    let mut backoff = cfg.backoff;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(due.next()) => {}
            kind = next_kind(&mut rx, &mut events_open) => {
                match kind {
                    Kind::Follow => follow(&ctx),
                    Kind::Sub | Kind::Resub | Kind::Gift => {
                        due.subs = due.subs.min(Instant::now());
                    }
                    _ => {}
                }
            }
            _ = crate::eventsub::signed_in(&mut sign_ins) => {
                debug!("new Twitch sign-in; reading the Twitch counts again");
                broadcaster = None;
                due = Due::all(Instant::now());
            }
            _ = session_tick(&mut sessions) => {
                debug!("EventSub has a new socket; reading the Twitch counts again");
                let now = Instant::now();
                for r in [Read::Viewers, Read::Subs, Read::Followers] {
                    let d = due.get(r);
                    *d = (*d).min(now);
                }
            }
        }
        let now = Instant::now();
        if due.next() > now {
            continue;
        }

        // Who to read for.
        let id = match &broadcaster {
            Some(id) => id.clone(),
            None => {
                let helix = ctx.helix.clone();
                let r = blocking(move || {
                    helix.ready().map_err(HelixError::Other)?;
                    helix.broadcaster()
                })
                .await;
                match r {
                    Ok(id) => {
                        broadcaster = Some(id.clone());
                        id
                    }
                    Err(HelixError::Unauthorized(m)) => {
                        signed_out(&ctx, &m, cfg.wait_ready);
                        due.hold(now + cfg.wait_ready);
                        continue;
                    }
                    Err(e) => {
                        let wait = cfg.wait_ready;
                        ctx.set(|s| {
                            s.state = "waiting";
                            s.message = Some(e.to_string());
                            s.retry_in_ms = Some(wait.as_millis() as u64);
                        });
                        debug!("Twitch counts waiting: {e}");
                        due.hold(now + wait);
                        continue;
                    }
                }
            }
        };

        for r in [Read::Viewers, Read::Subs, Read::Followers] {
            if !due.ready(r, Instant::now()) {
                continue;
            }
            let every = match r {
                Read::Viewers => cfg.viewers_every,
                _ => cfg.totals_every,
            };
            let helix = ctx.helix.clone();
            let b = id.clone();
            let result = blocking(move || match r {
                Read::Viewers => helix.get("streams", &[("user_id", &b), ("type", "live")]),
                Read::Subs => helix.get("subscriptions", &[("broadcaster_id", &b), ("first", "1")]),
                Read::Followers => helix.get(
                    "channels/followers",
                    &[("broadcaster_id", &b), ("first", "1")],
                ),
            })
            .await;
            ctx.set(|s| s.reads += 1);
            let now = Instant::now();
            match result {
                Ok(reply) => {
                    *due.get(r) = now + every;
                    backoff = cfg.backoff;
                    if let Err(e) = apply(&ctx, r, &reply.body) {
                        ctx.error(what(r), e);
                    }
                    // The bucket is empty: nothing more until it refills.
                    if reply.remaining == Some(0) {
                        let wait = reply
                            .reset_in
                            .unwrap_or(cfg.backoff)
                            .clamp(Duration::from_secs(1), cfg.backoff_max);
                        debug!(
                            ?wait,
                            "Twitch's rate limit bucket is empty; pausing the counts"
                        );
                        due.hold(now + wait);
                        break;
                    }
                }
                Err(HelixError::Unauthorized(m)) if m.to_lowercase().contains("scope") => {
                    *due.get(r) = now + every;
                    ctx.error(
                        what(r),
                        format!(
                            "the Twitch sign-in can't read {} ({m}); sign in again with `castwright-engine twitch-login`",
                            what(r)
                        ),
                    );
                }
                Err(HelixError::Unauthorized(m)) => {
                    broadcaster = None;
                    signed_out(&ctx, &m, cfg.wait_ready);
                    // Everything is read again once signed in.
                    due = Due::all(now);
                    due.hold(now + cfg.wait_ready);
                    break;
                }
                Err(HelixError::RateLimited(reset)) => {
                    let wait = reset
                        .filter(|d| !d.is_zero())
                        .unwrap_or(backoff)
                        .clamp(Duration::from_secs(1), cfg.backoff_max);
                    backoff = (backoff * 2).min(cfg.backoff_max);
                    ctx.set(|s| s.errors += 1);
                    warn!(retry_in = ?wait, "Twitch counts: rate limited (429); pausing");
                    ctx.set(|s| {
                        s.state = "backing_off";
                        s.message = Some("Twitch rate limited the counts (429)".into());
                        s.retry_in_ms = Some(wait.as_millis() as u64);
                    });
                    due.hold(now + wait);
                    break;
                }
                Err(HelixError::Other(e)) => {
                    *due.get(r) = now + every;
                    ctx.error(what(r), e);
                }
            }
        }
    }
}

fn what(r: Read) -> &'static str {
    match r {
        Read::Viewers => "viewers",
        Read::Subs => "subscribers",
        Read::Followers => "followers",
    }
}

/// Twitch refused the sign-in: say so, and stop showing a viewer count no one can vouch for.
fn signed_out(ctx: &Ctx, why: &str, wait: Duration) {
    let fresh = ctx.status.lock().unwrap().state != "signed_out";
    if fresh {
        warn!(
            "Twitch counts: the sign-in was refused ({why}); sign in again with `castwright-engine twitch-login`"
        );
    }
    ctx.set(|s| {
        s.state = "signed_out";
        s.errors += 1;
        s.viewers = None;
        s.message = Some(
            "Twitch refused the sign-in; sign in again with `castwright-engine twitch-login`"
                .into(),
        );
        s.retry_in_ms = Some(wait.as_millis() as u64);
    });
    ctx.write(keys::VIEWERS_TWITCH, Value::Null);
}

/// A follow between polls: one more follower, if the total is known.
fn follow(ctx: &Ctx) {
    let mut next = None;
    ctx.set(|s| {
        if let Some(n) = s.followers.as_mut() {
            *n += 1;
            next = Some(*n);
        }
    });
    if let Some(n) = next {
        debug!(followers = n, "Twitch follow");
        ctx.write(keys::FOLLOWERS_TWITCH, Value::from(n));
    }
}

/// One read's answer into the status and the data channel. A total that isn't there is an
/// error, never a zero.
fn apply(ctx: &Ctx, r: Read, body: &Value) -> Result<(), String> {
    let total = |what: &str| {
        body["total"]
            .as_u64()
            .ok_or_else(|| format!("Twitch's {what} answer had no total"))
    };
    match r {
        Read::Viewers => {
            let data = body["data"]
                .as_array()
                .ok_or("Twitch's streams answer had no data")?;
            let viewers = data
                .iter()
                .find(|s| s["type"] == "live")
                .and_then(|s| s["viewer_count"].as_u64());
            let (was, state) = {
                let s = ctx.status.lock().unwrap();
                (s.state, if viewers.is_some() { "live" } else { "offline" })
            };
            if was != state {
                info!(viewers = ?viewers, "Twitch is {state}");
            }
            ctx.set(|s| {
                if s.viewers != viewers {
                    debug!(viewers = ?viewers, "Twitch viewers");
                }
                s.state = state;
                s.viewers = viewers;
                s.retry_in_ms = None;
                if matches!(was, "signed_out" | "backing_off" | "waiting" | "starting") {
                    s.message = None;
                }
            });
            ctx.write(
                keys::VIEWERS_TWITCH,
                viewers.map_or(Value::Null, Value::from),
            );
        }
        Read::Subs => {
            let total = total("subscriptions")?;
            let points = body["points"].as_u64();
            ctx.set(|s| {
                if s.subs != Some(total) {
                    debug!(subs = total, points = ?points, "Twitch subscribers");
                }
                s.subs = Some(total);
                s.points = points;
            });
            ctx.write(keys::SUBS_TWITCH, Value::from(total));
        }
        Read::Followers => {
            let total = total("followers")?;
            ctx.set(|s| {
                if s.followers != Some(total) {
                    debug!(followers = total, "Twitch followers");
                }
                s.followers = Some(total);
            });
            ctx.write(keys::FOLLOWERS_TWITCH, Value::from(total));
        }
    }
    Ok(())
}

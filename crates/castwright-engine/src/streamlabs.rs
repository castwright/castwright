// SPDX-License-Identifier: AGPL-3.0-or-later
//! Streamlabs tips as stream events (Phase 2d, #433).
//!
//! The engine connects out to the Streamlabs Socket API (socket.io at `sockets.streamlabs.com`):
//! no public URL, no relay. Engine.IO and socket.io come from [`crate::socketio`], shared with
//! the StreamElements source. Streamlabs runs a socket.io 4 server that still takes Engine.IO 3
//! clients (checked 2026-12-11), so this asks for 4 and [`Config::eio`] can drop it to 3.
//!
//! - **Sign-in:** the channel's socket API token, sent as the `token` query on the socket URL.
//!   It lives in the keyring as `<service>/streamlabs`, stored with `castwright-engine
//!   streamlabs-login`, follows `CASTWRIGHT_KEYRING_SERVICE`, and `CASTWRIGHT_PLATFORMS=off`
//!   leaves it unread. A bad token gets a socket.io connect error ("Authentication error").
//! - **What's kept:** `event` messages of type `donation` become `platform: external, kind:
//!   donation`. Streamlabs' relayed copies of Twitch, YouTube and the rest (a `for` other than
//!   `streamlabs`: follows, subs, bits, raids, Super Chats…) and its own bookkeeping
//!   (`streamlabels`, `alertPlaying`…) are ignored: EventSub (#217) and YouTube live chat
//!   (#219) are the source for those, so nothing counts twice.
//! - **Test events:** a test alert from the Streamlabs dashboard carries `isTest`; it's kept
//!   with `test: true`, so it drives the alert box and never reaches the totals.
//! - **Drops:** a new socket after a backoff (1 s, doubling to a minute). A refused token waits
//!   for a new one instead of hammering Streamlabs.
//!
//! It runs as its own task on the async runtime; a panic is caught and restarted, and nothing
//! here can reach program output. No token, payload or viewer message is ever logged: the
//! token is in the socket URL, so every error is scrubbed of it before it goes anywhere.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::stream_events::{
    Amount, Kind, MAX_MESSAGE, MAX_NAME, MAX_PLATFORM_ID, Platform, StreamEvent, User,
};
use serde::Serialize;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::socketio::{Packet, Ws};
pub use crate::streamelements::Seen;
use crate::streamelements::{clip, currency, micros, text};

/// The Streamlabs Socket API.
pub const BASE_URL: &str = "wss://sockets.streamlabs.com";

/// Where the token lives under the sign-in service.
pub const KEYRING_ACCOUNT: &str = "streamlabs";

/// Names Streamlabs in socket errors.
const WHO: &str = "Streamlabs";

// ---------- the token ----------

/// The socket API token. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(…)")
    }
}

impl Token {
    /// A token as pasted. Errors never hold the token.
    pub fn new(token: &str) -> Result<Self, String> {
        let token = token.trim();
        if token.is_empty() {
            return Err("no token given".into());
        }
        if token.chars().any(char::is_whitespace) {
            return Err("the token has spaces in it; paste only the token".into());
        }
        Ok(Self(token.into()))
    }

    fn parse(stored: &str) -> Result<Self, String> {
        Self::new(stored).map_err(|e| format!("the stored Streamlabs token is unusable ({e}); store it again with `castwright-engine streamlabs-login`"))
    }

    /// Takes the token out of `s`, as sent and as encoded in the URL.
    fn scrub(&self, s: String) -> String {
        s.replace(&crate::socketio::encode(&self.0), "…")
            .replace(&self.0, "…")
    }
}

/// The stored token: `Ok(None)` when there's none, an error when platforms are off or the
/// keyring can't say.
pub fn stored_token() -> Result<Option<Token>, String> {
    crate::secrets::load_sign_in(KEYRING_ACCOUNT)?
        .map(|s| Token::parse(&s))
        .transpose()
}

/// Keeps `token` under the sign-in service, replacing any other.
pub fn store_token(token: &Token) -> Result<(), String> {
    crate::secrets::store_sign_in(KEYRING_ACCOUNT, &token.0)
}

// ---------- mapping ----------

/// An id Streamlabs sends as a string or a number.
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(n.to_string()),
        v => text(v),
    }
}

/// A donation's time: Unix seconds (a number or a string of digits) or RFC 3339.
fn when(v: &Value) -> Option<String> {
    let secs = match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()
        }
        Value::String(s) => {
            return castwright_core::stream_events::parse_rfc3339(s).map(|_| s.clone());
        }
        _ => None,
    }?;
    // Seconds, not milliseconds: anything past 3000-01-01 is something else.
    (secs > 0 && secs < 32_503_680_000).then(|| castwright_core::stream_events::rfc3339(secs))
}

/// One Streamlabs `event` as what the engine keeps: one entry per donation in its `message`
/// list, or one `Ignored` for anything else. `fallback_currency` is for a donation without
/// one. `now` is the time for a donation without its own.
///
/// A donation: `{type: "donation", for?: "streamlabs", event_id, message: [{id, _id, name,
/// from, amount, formatted_amount, currency, message, isTest, created_at}]}`. A relayed event
/// carries the account it came from in `for` (`twitch_account`, `youtube_account`…).
pub fn to_events(p: &Value, fallback_currency: &str, now: &str) -> Vec<Seen> {
    let Some(ty) = p["type"].as_str() else {
        return vec![Seen::Ignored("unknown".into())];
    };
    if let Some(account) = p["for"].as_str().filter(|f| *f != "streamlabs") {
        return vec![Seen::Ignored(clip(&format!("{ty} for {account}"), 60))];
    }
    if ty != "donation" {
        return vec![Seen::Ignored(clip(ty, 40))];
    }
    let items: Vec<&Value> = match &p["message"] {
        Value::Array(a) => a.iter().collect(),
        v @ Value::Object(_) => vec![v],
        _ => Vec::new(),
    };
    if items.is_empty() {
        return vec![Seen::Ignored("donation without a donation".into())];
    }
    items
        .into_iter()
        .map(|d| donation(p, d, fallback_currency, now))
        .collect()
}

fn donation(p: &Value, d: &Value, fallback_currency: &str, now: &str) -> Seen {
    let Some(micros) = micros(&d["amount"]) else {
        return Seen::Ignored("donation without an amount".into());
    };
    let test = d["isTest"].as_bool().unwrap_or(false) || p["isTest"].as_bool().unwrap_or(false);
    let currency = currency(&d["currency"])
        .or_else(|| currency(&json!(fallback_currency)))
        .unwrap_or_else(|| "USD".into());
    let display = text(&d["name"])
        .or_else(|| text(&d["from"]))
        .map(|s| clip(&s, MAX_NAME));
    let platform_id = id_text(&d["id"])
        .or_else(|| id_text(&d["donation_id"]))
        .or_else(|| text(&d["_id"]))
        .or_else(|| text(&p["event_id"]))
        .map(|s| clip(&format!("sl:{s}"), MAX_PLATFORM_ID));
    let at = when(&d["created_at"]).unwrap_or_else(|| now.to_string());
    let usd_cents = (currency == "USD").then_some(micros / 10_000);
    Seen::Tip(Box::new(StreamEvent {
        id: 0,
        platform_id,
        at,
        platform: Platform::External,
        kind: Kind::Donation,
        user: User {
            id: None,
            login: None,
            anonymous: display.is_none(),
            display: display.unwrap_or_default(),
        },
        amount: Some(Amount::Money { micros, currency }),
        usd_cents,
        message: text(&d["message"]).map(|s| clip(&s, MAX_MESSAGE)),
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        reward: None,
        test,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    }))
}

// ---------- status ----------

/// What `status` says about the client, under `platforms.streamlabs`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    /// `starting`, `waiting` (no token, or Streamlabs refused it), `connecting`, `live` or
    /// `offline`.
    pub state: &'static str,
    /// Whether a token is stored.
    pub signed_in: bool,
    /// Why it's waiting or offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Donations kept (test donations not included).
    pub tips: u64,
    /// Test donations from the Streamlabs dashboard.
    pub tests: u64,
    /// Events Streamlabs relayed that Castwright reads elsewhere, or doesn't map.
    pub ignored: u64,
    /// New sockets after a drop or a crash (tips in between are lost).
    pub restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
}

/// `status` when the client isn't running: platforms off, or no stream events store.
pub fn off_json(why: &str) -> Value {
    json!({ "state": "off", "disabled": true, "signed_in": false, "message": why })
}

// ---------- the client ----------

/// Where the tips go: the engine records them through the API.
pub type Sink = Arc<dyn Fn(StreamEvent) + Send + Sync>;
/// Where the token comes from: the keyring in the engine.
pub type TokenSource = Arc<dyn Fn() -> Result<Option<Token>, String> + Send + Sync>;

/// Settings. The defaults are Streamlabs'; tests point them at a fake.
#[derive(Debug, Clone)]
pub struct Config {
    /// `wss://sockets.streamlabs.com`; the socket.io path and the token are added.
    pub base_url: String,
    /// The Engine.IO version to ask for: 4 (socket.io 3+) or 3 (socket.io 2).
    pub eio: u8,
    /// The currency of a donation that carries none.
    pub test_currency: String,
    /// First wait after a drop; it doubles up to `backoff_max`.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// A socket that lasted this long resets the backoff.
    pub stable_after: Duration,
    /// How often to look again for a token, or after Streamlabs refused one.
    pub wait_ready: Duration,
    /// How long the handshake (open, connect) may take.
    pub handshake_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: BASE_URL.into(),
            eio: 4,
            test_currency: "USD".into(),
            backoff: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            stable_after: Duration::from_secs(60),
            wait_ready: Duration::from_secs(60),
            handshake_timeout: Duration::from_secs(15),
        }
    }
}

impl Config {
    /// The defaults, with `[streamlabs]` from the config: `currency` (for a donation without
    /// one) and `eio` (3 or 4). Unknown values are reported and left at the default.
    pub fn from_extra(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("streamlabs").and_then(|v| v.as_table()) else {
            return (c, problems);
        };
        if let Some(v) = t.get("currency") {
            match v.as_str().and_then(|s| currency(&json!(s))) {
                Some(cur) => c.test_currency = cur,
                None => problems.push("[streamlabs] currency is a 3-letter code".into()),
            }
        }
        if let Some(v) = t.get("eio") {
            match v.as_integer() {
                Some(3) => c.eio = 3,
                Some(4) => c.eio = 4,
                _ => problems.push("[streamlabs] eio is 3 or 4".into()),
            }
        }
        (c, problems)
    }

    /// The socket URL, token included. Never logged.
    fn url(&self, token: &Token) -> String {
        crate::socketio::url(
            &self.base_url,
            self.eio,
            &format!("&token={}", crate::socketio::encode(&token.0)),
        )
    }
}

/// The client's handle: its status.
#[derive(Clone)]
pub struct Streamlabs {
    status: Arc<Mutex<Status>>,
}

impl Default for Streamlabs {
    fn default() -> Self {
        Self::new()
    }
}

impl Streamlabs {
    pub fn new() -> Self {
        Self {
            status: Arc::new(Mutex::new(Status {
                state: "starting",
                ..Status::default()
            })),
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        serde_json::to_value(self.status()).unwrap_or(Value::Null)
    }

    /// Runs the client until the runtime stops.
    pub fn spawn(
        &self,
        cfg: Config,
        tokens: TokenSource,
        sink: Sink,
    ) -> tokio::task::JoinHandle<()> {
        let ctx = Arc::new(Ctx {
            cfg,
            tokens,
            sink,
            status: self.status.clone(),
        });
        tokio::spawn(supervise(ctx))
    }
}

struct Ctx {
    cfg: Config,
    tokens: TokenSource,
    sink: Sink,
    status: Arc<Mutex<Status>>,
}

impl Ctx {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }
}

/// How a session ended.
enum End {
    /// The socket dropped, or never opened: try again after the backoff.
    Dropped(String),
    /// Streamlabs refused the token: wait for a new one.
    Refused(String),
}

const REFUSED: &str =
    "Streamlabs refused the token; store a new one with `castwright-engine streamlabs-login`";

/// Keeps a session going: waits for a token, runs a session, and after a drop or a crash
/// starts another after a backoff.
async fn supervise(ctx: Arc<Ctx>) {
    let mut backoff = ctx.cfg.backoff;
    // A refused token: not tried again until the stored one changes.
    let mut refused: Option<Token> = None;
    loop {
        let tokens = ctx.tokens.clone();
        let token = tokio::task::spawn_blocking(move || tokens())
            .await
            .unwrap_or_else(|e| Err(format!("the keyring read crashed: {e}")));
        let wait = |why: String| {
            debug!("Streamlabs waiting: {why}");
            let w = ctx.cfg.wait_ready;
            ctx.set(|s| {
                s.state = "waiting";
                s.message = Some(why);
                s.retry_in_ms = Some(w.as_millis() as u64);
            });
            tokio::time::sleep(w)
        };
        let token = match token {
            Ok(Some(t)) => t,
            Ok(None) => {
                ctx.set(|s| s.signed_in = false);
                wait("no Streamlabs token (`castwright-engine streamlabs-login`)".into()).await;
                continue;
            }
            Err(e) => {
                wait(e).await;
                continue;
            }
        };
        ctx.set(|s| s.signed_in = true);
        if refused.as_ref() == Some(&token) {
            wait(REFUSED.into()).await;
            continue;
        }
        refused = None;
        ctx.set(|s| {
            s.state = "connecting";
            s.retry_in_ms = None;
        });
        let started = Instant::now();
        // Its own task, so a panic ends up here as an error instead of taking the loop down.
        let why = match tokio::spawn(session(ctx.clone(), token.clone())).await {
            Ok(End::Refused(why)) => {
                let why = token.scrub(why);
                warn!("Streamlabs refused the token: {why}");
                refused = Some(token);
                backoff = ctx.cfg.backoff;
                ctx.set(|s| s.restarts += 1);
                wait(format!("{REFUSED} ({why})")).await;
                continue;
            }
            Ok(End::Dropped(why)) => token.scrub(why),
            Err(e) if e.is_panic() => "the Streamlabs client crashed".to_string(),
            Err(e) => token.scrub(e.to_string()),
        };
        if started.elapsed() >= ctx.cfg.stable_after {
            backoff = ctx.cfg.backoff;
        }
        warn!(retry_in = ?backoff, "Streamlabs dropped: {why}; tips until the next socket are lost");
        ctx.set(|s| {
            s.state = "offline";
            s.message = Some(why);
            s.restarts += 1;
            s.retry_in_ms = Some(backoff.as_millis() as u64);
        });
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(ctx.cfg.backoff_max);
    }
}

async fn next(ws: &mut Ws, deadline: tokio::time::Instant) -> Result<Packet, String> {
    crate::socketio::next(ws, deadline, WHO).await
}

async fn send(ws: &mut Ws, t: String) -> Result<(), String> {
    crate::socketio::send(ws, t, WHO).await
}

/// A connect error that's about the token, not the server.
fn about_the_token(why: &str) -> bool {
    let w = why.to_ascii_lowercase();
    w.contains("auth") || w.contains("token")
}

/// One socket: open, connect, then read until it drops.
async fn session(ctx: Arc<Ctx>, token: Token) -> End {
    match run_session(&ctx, &token).await {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

enum Never {}

async fn run_session(ctx: &Ctx, token: &Token) -> Result<Never, End> {
    let drop = End::Dropped;
    let url = ctx.cfg.url(token);
    let hs = ctx.cfg.handshake_timeout;
    let (mut ws, _) = tokio::time::timeout(hs, tokio_tungstenite::connect_async(url.as_str()))
        .await
        .map_err(|_| drop("Streamlabs didn't answer the socket in time".into()))?
        .map_err(|e| drop(format!("couldn't open the Streamlabs socket: {e}")))?;
    let deadline = tokio::time::Instant::now() + hs;

    // Engine.IO open.
    let (ping_interval, ping_timeout) = loop {
        match next(&mut ws, deadline).await.map_err(drop)? {
            Packet::Open {
                ping_interval,
                ping_timeout,
            } => break (ping_interval, ping_timeout),
            Packet::Close => return Err(drop("Streamlabs closed the socket".into())),
            _ => {}
        }
    };
    // socket.io: v3+ clients ask for the default namespace; v2 servers connect it themselves.
    // Either way the token was checked on the way in, and a bad one gets a connect error.
    if ctx.cfg.eio >= 4 {
        send(&mut ws, "40".into()).await.map_err(drop)?;
    }
    loop {
        match next(&mut ws, deadline).await.map_err(drop)? {
            Packet::Connected => break,
            Packet::Ping(p) => send(&mut ws, format!("3{p}")).await.map_err(drop)?,
            Packet::Refused(why) if about_the_token(&why) => return Err(End::Refused(why)),
            Packet::Refused(why) => return Err(drop(why)),
            Packet::Close => return Err(drop("Streamlabs closed the socket".into())),
            _ => {}
        }
    }
    info!("Streamlabs tips live");
    ctx.set(|s| {
        s.state = "live";
        s.message = None;
        s.retry_in_ms = None;
    });

    // Engine.IO 3 clients ping; 4 servers do. Either way something arrives every interval.
    let quiet = ping_interval + ping_timeout;
    let mut pings =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_interval, ping_interval);
    let mut deadline = tokio::time::Instant::now() + quiet;
    loop {
        let p = tokio::select! {
            p = next(&mut ws, deadline) => p.map_err(drop)?,
            _ = pings.tick(), if ctx.cfg.eio < 4 => {
                send(&mut ws, "2".into()).await.map_err(drop)?;
                continue;
            }
        };
        deadline = tokio::time::Instant::now() + quiet;
        match p {
            Packet::Ping(p) => send(&mut ws, format!("3{p}")).await.map_err(drop)?,
            Packet::Event(name, v) if name == "event" => handle(ctx, &v),
            Packet::Refused(why) => return Err(drop(why)),
            Packet::Close => return Err(drop("Streamlabs closed the socket".into())),
            _ => {}
        }
    }
}

fn handle(ctx: &Ctx, v: &Value) {
    let now = castwright_core::stream_events::rfc3339(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    for seen in to_events(v, &ctx.cfg.test_currency, &now) {
        match seen {
            Seen::Tip(e) => {
                debug!(test = e.test, "Streamlabs donation");
                ctx.set(|s| {
                    if e.test {
                        s.tests += 1;
                    } else {
                        s.tips += 1;
                    }
                });
                (ctx.sink)(*e);
            }
            Seen::Ignored(ty) => {
                debug!(r#type = %ty, "Streamlabs event not kept");
                ctx.set(|s| s.ignored += 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-11T12:00:00Z";

    fn tips(v: Value) -> Vec<StreamEvent> {
        to_events(&v, "USD", NOW)
            .into_iter()
            .map(|s| match s {
                Seen::Tip(e) => *e,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_donation_keeps_name_amount_currency_and_message() {
        let e = &tips(json!({
            "type": "donation", "for": "streamlabs", "event_id": "evt-1",
            "message": [{"id": 96164121, "name": "SaraRira", "amount": "4.1000000000",
                         "formatted_amount": "$4.10", "currency": "brl", "message": "  hi  ",
                         "created_at": 1765454563, "_id": "abc"}]
        }))[0];
        assert_eq!((e.platform, e.kind), (Platform::External, Kind::Donation));
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 4_100_000,
                currency: "BRL".into()
            })
        );
        assert_eq!(e.usd_cents, None);
        assert_eq!(e.user.display, "SaraRira");
        assert_eq!(e.message.as_deref(), Some("hi"));
        assert_eq!(e.platform_id.as_deref(), Some("sl:96164121"));
        assert_eq!(e.at, "2025-12-11T12:02:43Z");
        assert!(!e.test);
        e.validate().unwrap();
    }

    #[test]
    fn odd_fields_fall_back() {
        // No `for`, a single object instead of a list, no name, no id, no time.
        let e = &tips(json!({"type": "donation", "event_id": "evt-9",
                             "message": {"amount": 12.34, "currency": "USD", "created_at": "soon"}}))
            [0];
        assert_eq!(e.usd_cents, Some(1234));
        assert_eq!(e.at, NOW);
        assert_eq!(e.platform_id.as_deref(), Some("sl:evt-9"));
        assert!(e.user.anonymous);
        e.validate().unwrap();
        // A donation without a currency takes the fallback.
        let Seen::Tip(e) = &to_events(
            &json!({"type": "donation", "message": [{"amount": 5, "from": "x"}]}),
            "CAD",
            NOW,
        )[0] else {
            panic!()
        };
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 5_000_000,
                currency: "CAD".into()
            })
        );
        assert_eq!(e.user.display, "x");
    }

    #[test]
    fn several_donations_in_one_event_are_each_kept() {
        let got = tips(json!({"type": "donation", "message": [
            {"id": 1, "name": "a", "amount": 1, "currency": "USD"},
            {"id": 2, "name": "b", "amount": 2, "currency": "USD"}
        ]}));
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].platform_id.as_deref(), Some("sl:2"));
    }

    #[test]
    fn test_donations_are_tests() {
        let e = &tips(json!({"type": "donation", "for": "streamlabs",
                             "message": [{"name": "Tester", "amount": 25, "isTest": true}]}))[0];
        assert!(e.test);
        let e = &tips(json!({"type": "donation", "isTest": true,
                             "message": [{"name": "Tester", "amount": 25}]}))[0];
        assert!(e.test);
    }

    #[test]
    fn relayed_and_bookkeeping_events_are_ignored() {
        for (v, why) in [
            (
                json!({"type": "follow", "for": "twitch_account", "message": [{"name": "x"}]}),
                "follow for twitch_account",
            ),
            (
                json!({"type": "bits", "for": "twitch_account", "message": [{"amount": 100}]}),
                "bits for twitch_account",
            ),
            (
                json!({"type": "superchat", "for": "youtube_account", "message": [{"amount": 5000000}]}),
                "superchat for youtube_account",
            ),
            (
                json!({"type": "donation", "for": "twitch_account", "message": [{"amount": 1}]}),
                "donation for twitch_account",
            ),
            (
                json!({"type": "streamlabels", "message": {"data": {}}}),
                "streamlabels",
            ),
            (
                json!({"type": "alertPlaying", "message": {"type": "donation"}}),
                "alertPlaying",
            ),
            (
                json!({"type": "donation", "message": []}),
                "donation without a donation",
            ),
            (
                json!({"type": "donation", "message": [{"name": "x"}]}),
                "donation without an amount",
            ),
            (json!("nonsense"), "unknown"),
        ] {
            assert_eq!(
                to_events(&v, "USD", NOW),
                [Seen::Ignored(why.into())],
                "{v}"
            );
        }
    }

    #[test]
    fn long_text_is_clipped_to_the_models_limits() {
        let long = "y".repeat(5000);
        let e = &tips(json!({"type": "donation", "message": [
            {"_id": long, "name": long, "message": long, "amount": 1, "currency": "USD"}]}))[0];
        e.validate().unwrap();
    }

    #[test]
    fn times_are_seconds_or_rfc_3339() {
        assert_eq!(when(&json!(0)), None);
        assert_eq!(
            when(&json!("1765454563")).as_deref(),
            Some("2025-12-11T12:02:43Z")
        );
        assert_eq!(
            when(&json!("2026-12-11T05:02:43.949Z")).as_deref(),
            Some("2026-12-11T05:02:43.949Z")
        );
        assert_eq!(when(&json!(1_765_454_563_000u64)), None, "milliseconds");
        assert_eq!(when(&json!("yesterday")), None);
    }

    #[test]
    fn tokens_never_print_and_are_scrubbed_from_errors() {
        let t = Token::new("  eyJ0eXAi.secret+part  ").unwrap();
        assert!(!format!("{t:?}").contains("secret"));
        assert!(Token::new("  ").is_err());
        let e = Token::new("two words").unwrap_err();
        assert!(!e.contains("two"), "{e}");
        assert_eq!(Token::parse("eyJ0eXAi.secret+part").unwrap(), t);
        let url = Config::default().url(&t);
        assert_eq!(
            url,
            "wss://sockets.streamlabs.com/socket.io/?EIO=4&transport=websocket&token=eyJ0eXAi.secret%2Bpart"
        );
        let scrubbed = t.scrub(format!("couldn't reach {url} with eyJ0eXAi.secret+part"));
        assert!(!scrubbed.contains("secret"), "{scrubbed}");
    }

    #[test]
    fn a_connect_error_about_the_token_is_a_refusal() {
        assert!(about_the_token("Authentication error"));
        assert!(about_the_token("invalid token"));
        assert!(!about_the_token("server is restarting"));
    }

    #[test]
    fn config_reads_its_table() {
        let extra: toml::Table =
            toml::from_str("[streamlabs]\ncurrency = \"cad\"\neio = 3\n").unwrap();
        let (c, problems) = Config::from_extra(&extra);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((c.test_currency.as_str(), c.eio), ("CAD", 3));
        let extra: toml::Table =
            toml::from_str("[streamlabs]\ncurrency = \"dollars\"\neio = 5\n").unwrap();
        let (c, problems) = Config::from_extra(&extra);
        assert_eq!(problems.len(), 2);
        assert_eq!((c.test_currency.as_str(), c.eio), ("USD", 4));
    }
}

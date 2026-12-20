// SPDX-License-Identifier: AGPL-3.0-or-later
//! Tips from `castwright-relay` as stream events (Phase 2d, #243).
//!
//! Ko-fi and Buy Me a Coffee only talk webhooks, and the engine never listens on the
//! internet. So they post to a small relay on a public host, and the engine connects out
//! to it over a WebSocket, the same direction as everything else. See `docs/relay.md`.
//!
//! - **Sign-in:** the relay's engine token lives in the keyring as `<service>/relay`, stored
//!   with `castwright-engine relay-login`. It follows `CASTWRIGHT_KEYRING_SERVICE`, and
//!   `CASTWRIGHT_PLATFORMS=off` leaves it unread. The relay's address is `[relay] url`.
//! - **Delivery:** the relay sends each held event; the engine records it and acks it. An
//!   event the store won't take yet (off air) isn't acked: it is tried again every
//!   [`Config::retry_later`], and the relay keeps it for 24 h. One that can never be recorded
//!   is acked and counted as dropped. A redelivery is de-duped by the source's id: the store
//!   keeps it as the event it already has, with no second alert, and it's counted under
//!   `repeats`, not `events`. The relay resends an event whose ack it never read (the socket
//!   dropped or was replaced first), so a repeat is normal after a reconnect.
//! - **Ko-fi:** donations, commissions and shop orders become `platform: external, kind:
//!   donation`; subscriptions become `member`. A private one shows as "Anonymous", with no
//!   message (the relay already dropped both).
//! - **Buy Me a Coffee** (#244): `donation.created` becomes `kind: donation`,
//!   `membership.started` `member`. `donation.refunded` and `membership.cancelled` come in as a
//!   `refund`: a note on the hit list that's never counted (the original stays in the totals).
//!   A private supporter shows as "Anonymous" with no message, and a dashboard test (`live_mode:
//!   false`) is a test event: shown, never counted.
//! - **Patreon** (#434): `members:pledge:create` (or `members:create` with an active pledge;
//!   the relay gives both one id) becomes `kind: member`, the tier's title in the amount and a
//!   US dollar pledge in the dollar total. `members:pledge:delete` comes in as a `refund` note,
//!   "Pledge cancelled", never counted. A pledge that comes in off air is held like a tip and
//!   recorded on go-live, but quietly: hit list, totals and credits, never the alert box.
//! - **Treat menu** (#442): the booth's menu ([`castwright_api::treats`]) goes to the relay
//!   on every new socket and after every change, as `{"type":"menu","menu":{…}}`. The relay's
//!   answer (`menu_saved`, or `menu_refused` with why) shows in the status as `menu` and
//!   `menu_error`.
//! - **Drops:** a new socket after a backoff (1 s, doubling to a minute). A refused token
//!   waits for a new one.
//!
//! It runs as its own task; a panic is caught and restarted, and nothing here can reach
//! program output. No token, payload or viewer message is ever logged.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::stream_events::{
    Amount, Kind, MAX_MESSAGE, MAX_NAME, MAX_PLATFORM_ID, Platform, StreamEvent, User,
    parse_rfc3339, rfc3339,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::streamelements::{clip, currency, micros, text};

/// Where the engine token lives under the sign-in service.
pub const KEYRING_ACCOUNT: &str = "relay";

/// The close code the relay sends when another engine took over the socket.
pub const CLOSE_REPLACED: u16 = 4000;

/// The stored engine token: `Ok(None)` when there's none.
pub fn stored_token() -> Result<Option<String>, String> {
    Ok(crate::secrets::load_sign_in(KEYRING_ACCOUNT)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// Checks and keeps the engine token. Errors never hold it.
pub fn store_token(token: &str) -> Result<(), String> {
    let t = token.trim();
    if t.is_empty() {
        return Err("no token given".into());
    }
    if t.chars().any(char::is_whitespace) {
        return Err("the token has spaces in it; paste only the token".into());
    }
    crate::secrets::store_sign_in(KEYRING_ACCOUNT, t)
}

// ---------- mapping ----------

/// One relayed event as a stream event, or why it can't be one.
pub fn to_event(
    source: &str,
    id: &str,
    data: &Value,
    received_at: u64,
) -> Result<StreamEvent, String> {
    match source {
        "kofi" => kofi_event(id, data, received_at),
        "bmac" => bmac_event(id, data, received_at),
        "patreon" => patreon_event(id, data, received_at),
        other => Err(format!("unknown source `{}`", clip(other, 20))),
    }
}

/// A Ko-fi webhook's fields (as the relay kept them) as a stream event.
pub fn kofi_event(id: &str, d: &Value, received_at: u64) -> Result<StreamEvent, String> {
    let ty = d["type"].as_str().unwrap_or("Donation");
    let micros = micros(&d["amount"]).ok_or("no amount")?;
    let currency = currency(&d["currency"]).ok_or("no currency")?;
    let public = d["is_public"].as_bool().unwrap_or(false);
    let name = public
        .then(|| text(&d["from_name"]))
        .flatten()
        .map(|s| clip(&s, MAX_NAME));
    let message = public
        .then(|| text(&d["message"]))
        .flatten()
        .map(|s| clip(&s, MAX_MESSAGE));
    let at = text(&d["timestamp"])
        .filter(|t| parse_rfc3339(t).is_some())
        .unwrap_or_else(|| rfc3339(received_at));
    let usd_cents = (currency == "USD").then_some(micros / 10_000);
    let (kind, amount) = if ty == "Subscription" {
        let tier = text(&d["tier_name"]).map(|s| clip(&s, 40));
        (Kind::Member, Amount::Subs { count: 1, tier })
    } else {
        // Donation, Commission, Shop Order, and anything Ko-fi adds later that has a price.
        (Kind::Donation, Amount::Money { micros, currency })
    };
    Ok(StreamEvent {
        id: 0,
        platform_id: Some(clip(&format!("kofi:{id}"), MAX_PLATFORM_ID)),
        at,
        platform: Platform::External,
        kind,
        user: User {
            id: None,
            login: None,
            anonymous: name.is_none(),
            display: name.unwrap_or_else(|| "Anonymous".into()),
        },
        amount: Some(amount),
        usd_cents,
        message,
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
    })
}

/// A Buy Me a Coffee webhook's fields (as the relay kept them) as a stream event.
pub fn bmac_event(id: &str, d: &Value, received_at: u64) -> Result<StreamEvent, String> {
    let ty = d["type"].as_str().unwrap_or_default();
    let (kind, refund, note, when) = match ty {
        "donation.created" => (Kind::Donation, false, None, "created_at"),
        "donation.refunded" => (Kind::Donation, true, Some("Refunded"), "refunded_at"),
        "membership.started" => (Kind::Member, false, None, "started_at"),
        "membership.cancelled" => (
            Kind::Member,
            true,
            Some("Membership cancelled"),
            "canceled_at",
        ),
        other => return Err(format!("unknown BMAC type `{}`", clip(other, 40))),
    };
    let public = d["is_public"].as_bool().unwrap_or(false);
    let name = public
        .then(|| text(&d["supporter_name"]))
        .flatten()
        .map(|s| clip(&s, MAX_NAME));
    let message = match note {
        Some(n) => Some(n.to_string()),
        None => public
            .then(|| text(&d["support_note"]))
            .flatten()
            .map(|s| clip(&s, MAX_MESSAGE)),
    };
    let secs = d[when]
        .as_u64()
        .or_else(|| d["created"].as_u64())
        .filter(|s| *s > 0)
        .unwrap_or(received_at);
    let money = micros(&d["amount"]).zip(currency(&d["currency"]));
    let usd_cents = money
        .as_ref()
        .and_then(|(m, c)| (c == "USD").then_some(m / 10_000));
    let amount = if kind == Kind::Member {
        let tier = text(&d["membership_level_name"]).map(|s| clip(&s, 40));
        Amount::Subs { count: 1, tier }
    } else {
        let (micros, currency) = money.ok_or("no amount or currency")?;
        Amount::Money { micros, currency }
    };
    Ok(StreamEvent {
        id: 0,
        platform_id: Some(clip(&format!("bmac:{id}"), MAX_PLATFORM_ID)),
        at: rfc3339(secs),
        platform: Platform::External,
        kind,
        user: User {
            id: None,
            login: None,
            anonymous: name.is_none(),
            display: name.unwrap_or_else(|| "Anonymous".into()),
        },
        amount: Some(amount),
        usd_cents,
        message,
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        reward: None,
        test: d["live_mode"].as_bool() == Some(false),
        ack: false,
        hidden: false,
        message_removed: false,
        refund,
    })
}

/// A Patreon webhook's fields (as the relay kept them) as a stream event.
pub fn patreon_event(id: &str, d: &Value, received_at: u64) -> Result<StreamEvent, String> {
    let ty = d["type"].as_str().unwrap_or_default();
    let (refund, message) = match ty {
        "members:pledge:create" | "members:create" => (false, None),
        "members:pledge:delete" => (true, Some("Pledge cancelled".to_string())),
        other => return Err(format!("unknown Patreon trigger `{}`", clip(other, 40))),
    };
    let name = text(&d["full_name"]).map(|s| clip(&s, MAX_NAME));
    let tier = text(&d["tier_title"]).map(|s| clip(&s, 40));
    let usd_cents = (!refund && currency(&d["currency"]).as_deref() == Some("USD"))
        .then(|| d["amount_cents"].as_u64())
        .flatten();
    // A new pledge is dated by when it started; a cancellation by when the relay heard of it.
    let at = (!refund)
        .then(|| text(&d["pledge_relationship_start"]))
        .flatten()
        .and_then(|t| parse_rfc3339(&t))
        .filter(|s| *s > 0)
        .map(|s| rfc3339(s as u64))
        .unwrap_or_else(|| rfc3339(received_at));
    Ok(StreamEvent {
        id: 0,
        platform_id: Some(clip(&format!("patreon:{id}"), MAX_PLATFORM_ID)),
        at,
        platform: Platform::External,
        kind: Kind::Member,
        user: User {
            id: None,
            login: None,
            anonymous: name.is_none(),
            display: name.unwrap_or_else(|| "Anonymous".into()),
        },
        amount: Some(Amount::Subs { count: 1, tier }),
        usd_cents,
        message,
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        reward: None,
        test: false,
        ack: false,
        hidden: false,
        message_removed: false,
        refund,
    })
}

// ---------- status ----------

/// What `status` says about the client, under `platforms.relay`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    /// `starting`, `waiting` (no token, or the relay refused it), `connecting`, `live` or
    /// `offline`.
    pub state: &'static str,
    /// Whether an engine token is stored.
    pub signed_in: bool,
    /// Why it's waiting or offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Events recorded (repeats not included).
    pub events: u64,
    /// Redeliveries of an event the store already had: acked, not recorded again.
    pub repeats: u64,
    /// Events the store won't take yet (off air), held for another try.
    pub later: u64,
    /// Events that could never be recorded, acked and dropped.
    pub dropped: u64,
    /// New sockets after a drop or a crash.
    pub restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
    /// The treat menu at the relay: `sent`, `saved` or `refused`; left out with no menu.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub menu: &'static str,
    /// Why the relay refused the menu.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu_error: Option<String>,
}

/// `status` when the client isn't running.
pub fn off_json(why: &str) -> Value {
    json!({ "state": "off", "disabled": true, "signed_in": false, "message": why })
}

// ---------- the client ----------

/// What became of one event handed to the sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Recorded: ack it.
    Kept,
    /// A repeat of one already recorded: ack it, but it's not a new event.
    Repeat,
    /// The stream is off air: try again later, don't ack.
    OffAir,
    /// Not now (the disk failed): try again later, don't ack.
    Later(String),
    /// Never: ack it so the relay lets it go.
    Dropped(String),
}

/// How the API's answer to `record_stream_event` settles a relayed event: recorded is kept,
/// `{"duplicate": true}` is a repeat; not live (`409`) or a disk error (`5xx`) is for later;
/// anything else (an event the store refuses) is dropped.
pub fn delivery(r: Result<Value, castwright_api::ApiError>) -> Delivery {
    match r {
        Ok(v) if v["duplicate"] == true => Delivery::Repeat,
        Ok(_) => Delivery::Kept,
        Err(e) if e.code.as_u16() == 409 => Delivery::OffAir,
        Err(e) if e.code.is_server_error() => Delivery::Later(e.message),
        Err(e) => Delivery::Dropped(e.message),
    }
}

/// Where events go: the engine records them through the API. The flag is whether it may
/// alert: false for a Patreon pledge held from off air (#434), recorded with
/// `record_stream_event_quietly`.
pub type Sink = Arc<dyn Fn(StreamEvent, bool) -> Delivery + Send + Sync>;

/// Whether `e`, refused because the stream was off air, should stay off the alert box when
/// it's recorded later: a new Patreon pledge (#434). A tip held from off air still alerts.
pub fn quiet_after_off_air(e: &StreamEvent) -> bool {
    !e.refund
        && e.platform == Platform::External
        && e.platform_id
            .as_deref()
            .is_some_and(|p| p.starts_with("patreon:"))
}
/// Where the engine token comes from: the keyring in the engine.
pub type TokenSource = Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync>;

/// Settings. `url` comes from `[relay] url`; tests shorten the times.
#[derive(Debug, Clone)]
pub struct Config {
    /// The relay's engine socket, `wss://relay.example.com/engine`.
    pub url: Option<String>,
    /// First wait after a drop; it doubles up to `backoff_max`.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// A socket that lasted this long resets the backoff.
    pub stable_after: Duration,
    /// How often to look again for a token, or after the relay refused one.
    pub wait_ready: Duration,
    /// How long opening the socket may take.
    pub handshake_timeout: Duration,
    /// How long the socket may stay silent (the relay pings every 30 s).
    pub quiet: Duration,
    /// How often an event the store wouldn't take yet is tried again.
    pub retry_later: Duration,
    /// The treat menu to keep the relay's `/treats` page in step with (#442).
    pub menu: Option<tokio::sync::watch::Receiver<Option<Value>>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            url: None,
            backoff: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            stable_after: Duration::from_secs(60),
            wait_ready: Duration::from_secs(60),
            handshake_timeout: Duration::from_secs(15),
            quiet: Duration::from_secs(90),
            retry_later: Duration::from_secs(30),
            menu: None,
        }
    }
}

/// Whether `url`'s host is this machine.
fn loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or_default()
            .trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or_default()
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Config {
    /// The defaults, with `[relay] url` from the config. A bad value is reported and the
    /// client stays off.
    pub fn from_extra(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("relay").and_then(|v| v.as_table()) else {
            return (c, problems);
        };
        match t.get("url").map(|v| v.as_str().map(str::trim)) {
            None => {}
            Some(Some(u)) if u.starts_with("wss://") => c.url = Some(u.into()),
            // Plain ws:// only to this machine: the token would cross the internet in clear.
            Some(Some(u)) if u.starts_with("ws://") && loopback(u) => c.url = Some(u.into()),
            Some(Some(u)) if u.starts_with("ws://") => {
                problems.push("[relay] url must be wss:// (ws:// only to localhost)".into())
            }
            Some(_) => problems.push("[relay] url is a wss:// address".into()),
        }
        (c, problems)
    }
}

/// The client's handle: its status.
#[derive(Clone)]
pub struct RelayClient {
    status: Arc<Mutex<Status>>,
}

impl Default for RelayClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayClient {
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

    /// Runs the client until the runtime stops. Without `cfg.url` it only reports that.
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
    Dropped(String),
    Refused(String),
}

const REFUSED: &str =
    "the relay refused the engine token; store the right one with `castwright-engine relay-login`";

async fn supervise(ctx: Arc<Ctx>) {
    let Some(url) = ctx.cfg.url.clone() else {
        ctx.set(|s| {
            s.state = "off";
            s.message = Some("no [relay] url in the config".into());
        });
        return;
    };
    let mut backoff = ctx.cfg.backoff;
    let mut refused: Option<String> = None;
    loop {
        let tokens = ctx.tokens.clone();
        let token = tokio::task::spawn_blocking(move || tokens())
            .await
            .unwrap_or_else(|e| Err(format!("the keyring read crashed: {e}")));
        let wait = |why: String| {
            debug!("relay waiting: {why}");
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
                wait("no relay token (`castwright-engine relay-login`)".into()).await;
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
        let why = match tokio::spawn(session(ctx.clone(), url.clone(), token.clone())).await {
            Ok(End::Refused(why)) => {
                warn!("the relay refused the engine token: {why}");
                refused = Some(token);
                backoff = ctx.cfg.backoff;
                ctx.set(|s| {
                    s.restarts += 1;
                    s.later = 0;
                });
                wait(REFUSED.into()).await;
                continue;
            }
            Ok(End::Dropped(why)) => why,
            Err(e) if e.is_panic() => "the relay client crashed".to_string(),
            Err(e) => e.to_string(),
        };
        if started.elapsed() >= ctx.cfg.stable_after {
            backoff = ctx.cfg.backoff;
        }
        warn!(retry_in = ?backoff, "relay dropped: {why}; it holds tips until the next socket");
        ctx.set(|s| {
            s.state = "offline";
            s.message = Some(why);
            s.later = 0;
            s.restarts += 1;
            s.retry_in_ms = Some(backoff.as_millis() as u64);
        });
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(ctx.cfg.backoff_max);
    }
}

async fn session(ctx: Arc<Ctx>, url: String, token: String) -> End {
    match run_session(&ctx, &url, &token).await {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

enum Never {}

/// One relayed event, as the relay sends it.
#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    source: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    received_at: u64,
    #[serde(default)]
    data: Value,
    /// Why the relay refused the menu (`menu_refused`).
    #[serde(default)]
    why: String,
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ack(ws: &mut Ws, seq: u64) -> Result<(), End> {
    ws.send(Message::Text(
        json!({"type": "ack", "seq": seq}).to_string().into(),
    ))
    .await
    .map_err(|e| End::Dropped(format!("relay socket: {e}")))
}

/// Sends the treat menu, if there is one.
async fn send_menu(ctx: &Ctx, ws: &mut Ws, menu: Option<Value>) -> Result<(), End> {
    let Some(menu) = menu else {
        return Ok(());
    };
    ws.send(Message::Text(
        json!({"type": "menu", "menu": menu}).to_string().into(),
    ))
    .await
    .map_err(|e| End::Dropped(format!("relay socket: {e}")))?;
    ctx.set(|s| {
        s.menu = "sent";
        s.menu_error = None;
    });
    Ok(())
}

/// What became of one handed to the sink.
enum Outcome {
    /// Recorded or dropped: ack it.
    Settled,
    /// Try again later.
    Later,
    /// Try again later: the stream is off air.
    OffAir,
}

/// Hands `e` to the sink, with or without its alert.
fn deliver(ctx: &Ctx, e: StreamEvent, alert: bool) -> Outcome {
    match (ctx.sink)(e, alert) {
        Delivery::Kept => {
            ctx.set(|s| s.events += 1);
            Outcome::Settled
        }
        Delivery::Repeat => {
            debug!("relayed event was a repeat");
            ctx.set(|s| s.repeats += 1);
            Outcome::Settled
        }
        Delivery::Dropped(why) => {
            debug!("relayed event dropped: {why}");
            ctx.set(|s| s.dropped += 1);
            Outcome::Settled
        }
        Delivery::OffAir => {
            debug!("relayed event held for the show");
            Outcome::OffAir
        }
        Delivery::Later(why) => {
            debug!("relayed event held for later: {why}");
            Outcome::Later
        }
    }
}

async fn run_session(ctx: &Ctx, url: &str, token: &str) -> Result<Never, End> {
    let drop = End::Dropped;
    let mut req = url
        .into_client_request()
        .map_err(|e| drop(format!("bad relay url: {e}")))?;
    let auth = format!("Bearer {token}")
        .parse()
        .map_err(|_| End::Refused("the token isn't a valid header value".into()))?;
    req.headers_mut().insert("Authorization", auth);
    let (mut ws, _) = match tokio::time::timeout(
        ctx.cfg.handshake_timeout,
        tokio_tungstenite::connect_async(req),
    )
    .await
    {
        Err(_) => return Err(drop("the relay didn't answer in time".into())),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(r)))
            if r.status().as_u16() == 401 || r.status().as_u16() == 403 =>
        {
            return Err(End::Refused(format!("HTTP {}", r.status().as_u16())));
        }
        Ok(Err(e)) => return Err(drop(format!("couldn't open the relay socket: {e}"))),
        Ok(Ok(x)) => x,
    };
    info!("relay live");
    ctx.set(|s| {
        s.state = "live";
        s.message = None;
        s.retry_in_ms = None;
    });

    let mut menu = ctx.cfg.menu.clone();
    if let Some(rx) = menu.as_mut() {
        let m = rx.borrow_and_update().clone();
        send_menu(ctx, &mut ws, m).await?;
    }

    // Events the store wouldn't take yet, by seq, and whether each may still alert.
    let mut later: Vec<(u64, StreamEvent, bool)> = Vec::new();
    let mut retry = tokio::time::interval(ctx.cfg.retry_later);
    retry.tick().await;
    let mut deadline = tokio::time::Instant::now() + ctx.cfg.quiet;
    loop {
        let msg = tokio::select! {
            m = tokio::time::timeout_at(deadline, ws.next()) => m,
            _ = retry.tick(), if !later.is_empty() => {
                let mut still = Vec::new();
                for (seq, e, alert) in std::mem::take(&mut later) {
                    match deliver(ctx, e.clone(), alert) {
                        Outcome::Settled => ack(&mut ws, seq).await?,
                        Outcome::OffAir => {
                            let alert = alert && !quiet_after_off_air(&e);
                            still.push((seq, e, alert));
                        }
                        Outcome::Later => still.push((seq, e, alert)),
                    }
                }
                later = still;
                ctx.set(|s| s.later = later.len() as u64);
                continue;
            }
            changed = async {
                match menu.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                match (changed, menu.as_mut()) {
                    (Ok(()), Some(rx)) => {
                        let m = rx.borrow_and_update().clone();
                        send_menu(ctx, &mut ws, m).await?;
                    }
                    // The menu's keeper is gone: nothing more will change.
                    _ => menu = None,
                }
                continue;
            }
        };
        let msg = match msg {
            Err(_) => return Err(drop("the relay went quiet".into())),
            Ok(None) => return Err(drop("the socket ended".into())),
            Ok(Some(Err(e))) => return Err(drop(format!("relay socket: {e}"))),
            Ok(Some(Ok(m))) => m,
        };
        deadline = tokio::time::Instant::now() + ctx.cfg.quiet;
        match msg {
            Message::Text(t) => {
                let Ok(f) = serde_json::from_str::<Frame>(&t) else {
                    continue;
                };
                match f.ty.as_str() {
                    "menu_saved" => {
                        info!("relay saved the treat menu");
                        ctx.set(|s| {
                            s.menu = "saved";
                            s.menu_error = None;
                        });
                        continue;
                    }
                    "menu_refused" => {
                        warn!("relay refused the treat menu: {}", clip(&f.why, 200));
                        ctx.set(|s| {
                            s.menu = "refused";
                            s.menu_error = Some(clip(&f.why, 200).to_string());
                        });
                        continue;
                    }
                    _ => {}
                }
                if f.ty != "event" || f.seq == 0 {
                    continue;
                }
                if later.iter().any(|(s, _, _)| *s == f.seq) {
                    continue;
                }
                match to_event(&f.source, &f.id, &f.data, f.received_at) {
                    Err(why) => {
                        debug!(source = %clip(&f.source, 20), "relayed event not kept: {why}");
                        ctx.set(|s| s.dropped += 1);
                        ack(&mut ws, f.seq).await?;
                    }
                    Ok(e) => match deliver(ctx, e.clone(), true) {
                        Outcome::Settled => ack(&mut ws, f.seq).await?,
                        o => {
                            let alert = !(matches!(o, Outcome::OffAir) && quiet_after_off_air(&e));
                            later.push((f.seq, e, alert));
                            ctx.set(|s| s.later = later.len() as u64);
                        }
                    },
                }
            }
            Message::Close(c) => {
                return Err(drop(match c {
                    Some(c) if u16::from(c.code) == CLOSE_REPLACED => {
                        "another engine connected to the relay with this token".into()
                    }
                    Some(c) => format!("the relay closed the socket ({})", u16::from(c.code)),
                    None => "the relay closed the socket".into(),
                }));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let all: Value = serde_json::from_str(include_str!(
            "../../castwright-relay/tests/fixtures/kofi.json"
        ))
        .unwrap();
        // What the relay passes on: the checked, trimmed fields.
        let post = all[name].to_string();
        match castwright_relay::kofi::check(Some(&post), "made-up-verification-token") {
            castwright_relay::kofi::Checked::Kept { data, .. } => data,
            other => panic!("fixture {name}: {other:?}"),
        }
    }

    #[test]
    fn a_kofi_donation_is_an_external_donation() {
        let e = kofi_event("tx1", &fixture("donation"), 0).unwrap();
        e.validate().unwrap();
        assert_eq!((e.platform, e.kind), (Platform::External, Kind::Donation));
        assert_eq!(e.platform_id.as_deref(), Some("kofi:tx1"));
        assert_eq!(e.user.display, "Ko-fi Team");
        assert!(!e.user.anonymous);
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 3_000_000,
                currency: "USD".into()
            })
        );
        assert_eq!(e.usd_cents, Some(300));
        assert_eq!(
            e.message.as_deref(),
            Some("Good luck with the integration!")
        );
        assert_eq!(e.at, "2026-12-07T20:04:30Z");
    }

    #[test]
    fn a_private_one_is_anonymous_with_no_message() {
        // Even if a name and message got through, a private tip shows neither.
        let mut d = fixture("private");
        d["from_name"] = "Quiet Supporter".into();
        d["message"] = "secret".into();
        let e = kofi_event("tx2", &d, 0).unwrap();
        e.validate().unwrap();
        assert!(e.user.anonymous);
        assert_eq!(e.user.display, "Anonymous");
        assert_eq!(e.message, None);
        assert_eq!(e.usd_cents, None, "EUR isn't counted as dollars");
    }

    #[test]
    fn a_subscription_is_a_member_and_a_shop_order_a_donation() {
        let m = kofi_event("tx3", &fixture("subscription"), 0).unwrap();
        m.validate().unwrap();
        assert_eq!(m.kind, Kind::Member);
        assert_eq!(
            m.amount,
            Some(Amount::Subs {
                count: 1,
                tier: Some("Bronze".into())
            })
        );
        assert_eq!(m.usd_cents, Some(500));
        let s = kofi_event("tx4", &fixture("shop_order"), 0).unwrap();
        s.validate().unwrap();
        assert_eq!(s.kind, Kind::Donation);
        assert_eq!(s.message, None);
        assert_eq!(
            s.amount,
            Some(Amount::Money {
                micros: 12_500_000,
                currency: "GBP".into()
            })
        );
    }

    #[test]
    fn a_bad_time_takes_the_relays_and_junk_is_refused() {
        let mut d = fixture("donation");
        d["timestamp"] = "yesterday".into();
        let e = kofi_event("tx", &d, 1_765_000_000).unwrap();
        assert_eq!(e.at, rfc3339(1_765_000_000));
        d["amount"] = "free".into();
        assert!(kofi_event("tx", &d, 0).is_err());
        assert!(to_event("paypal", "x", &d, 0).is_err());
    }

    const BMAC_SECRET: &str = "made-up-bmac-signing-secret";

    /// A BMAC fixture as the relay passes it on: signed, checked and trimmed.
    fn bmac(name: &str) -> (String, Value) {
        let all: Value = serde_json::from_str(include_str!(
            "../../castwright-relay/tests/fixtures/bmac.json"
        ))
        .unwrap();
        let body = serde_json::to_vec(&all[name]).unwrap();
        let sig = castwright_relay::bmac::sign(&body, BMAC_SECRET);
        match castwright_relay::bmac::check(&body, Some(&sig), BMAC_SECRET) {
            castwright_relay::bmac::Checked::Kept { id, data } => (id, data),
            other => panic!("fixture {name}: {other:?}"),
        }
    }

    fn bmac_of(name: &str) -> StreamEvent {
        let (id, d) = bmac(name);
        let e = to_event("bmac", &id, &d, 0).unwrap();
        e.validate().unwrap();
        e
    }

    #[test]
    fn a_bmac_donation_is_an_external_donation() {
        let e = bmac_of("donation");
        assert_eq!((e.platform, e.kind), (Platform::External, Kind::Donation));
        assert_eq!(
            e.platform_id.as_deref(),
            Some("bmac:donation.created:98765")
        );
        assert_eq!(e.user.display, "Alex");
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 15_000_000,
                currency: "USD".into()
            })
        );
        assert_eq!(e.usd_cents, Some(1500));
        assert_eq!(e.message.as_deref(), Some("Keep up the great work!"));
        assert_eq!(e.at, "2026-12-07T20:00:00Z");
        assert!(!e.test && !e.refund);
    }

    #[test]
    fn a_private_bmac_supporter_is_anonymous_with_no_message() {
        let e = bmac_of("private");
        assert!(e.user.anonymous);
        assert_eq!(e.user.display, "Anonymous");
        assert_eq!(e.message, None);
        assert_eq!(e.usd_cents, None, "EUR isn't counted as dollars");
        // Even if a name and note got through, a private one shows neither.
        let (id, mut d) = bmac("private");
        d["supporter_name"] = "Quiet Supporter".into();
        d["support_note"] = "secret".into();
        let e = bmac_event(&id, &d, 0).unwrap();
        assert!(e.user.anonymous);
        assert_eq!(e.message, None);
    }

    #[test]
    fn a_bmac_membership_is_a_member_and_its_undoing_a_refund_note() {
        let m = bmac_of("membership");
        assert_eq!(m.kind, Kind::Member);
        assert_eq!(
            m.amount,
            Some(Amount::Subs {
                count: 1,
                tier: Some("Gold supporter".into())
            })
        );
        assert_eq!(m.usd_cents, Some(1000));
        assert!(!m.refund);

        let r = bmac_of("refund");
        assert_eq!(r.kind, Kind::Donation);
        assert!(r.refund);
        assert_eq!(
            r.platform_id.as_deref(),
            Some("bmac:donation.refunded:98765")
        );
        assert_eq!(r.message.as_deref(), Some("Refunded"));
        assert_eq!(r.user.display, "Alex");

        let c = bmac_of("cancelled");
        assert_eq!(c.kind, Kind::Member);
        assert!(c.refund);
        assert_eq!(c.message.as_deref(), Some("Membership cancelled"));
    }

    #[test]
    fn a_bmac_dashboard_test_is_a_test_event() {
        let e = bmac_of("test_donation");
        assert!(e.test);
        assert_eq!(
            e.platform_id.as_deref(),
            Some("bmac:test:1796673600:donation.created:1")
        );
    }

    #[test]
    fn a_bmac_donation_without_an_amount_is_refused() {
        let (id, mut d) = bmac("donation");
        d.as_object_mut().unwrap().remove("amount");
        assert!(bmac_event(&id, &d, 0).is_err());
        d["type"] = "wishlist_payment.created".into();
        assert!(bmac_event(&id, &d, 0).is_err());
    }

    const PATREON_SECRET: &str = "made-up-patreon-webhook-secret";

    /// A Patreon fixture as the relay passes it on: signed, checked and trimmed.
    fn patreon(name: &str, trigger: &str) -> (String, Value) {
        let all: Value = serde_json::from_str(include_str!(
            "../../castwright-relay/tests/fixtures/patreon.json"
        ))
        .unwrap();
        let body = serde_json::to_vec(&all[name]).unwrap();
        let sig = castwright_relay::patreon::sign(&body, PATREON_SECRET);
        match castwright_relay::patreon::check(&body, Some(trigger), Some(&sig), PATREON_SECRET) {
            castwright_relay::patreon::Checked::Kept { id, data } => (id, data),
            other => panic!("fixture {name}: {other:?}"),
        }
    }

    #[test]
    fn a_new_patron_is_an_external_member_with_the_tier() {
        for trigger in ["members:pledge:create", "members:create"] {
            let (id, d) = patreon("pledge_create", trigger);
            let e = to_event("patreon", &id, &d, 0).unwrap();
            e.validate().unwrap();
            assert_eq!((e.platform, e.kind), (Platform::External, Kind::Member));
            assert_eq!(
                e.platform_id.as_deref(),
                Some("patreon:create:0b1a2c3d-1111-4a4a-9b9b-000000000001"),
                "{trigger}: both create triggers are one event"
            );
            assert_eq!(e.user.display, "Pat Ron");
            assert!(!e.user.anonymous);
            assert_eq!(
                e.amount,
                Some(Amount::Subs {
                    count: 1,
                    tier: Some("Signed builds".into())
                })
            );
            assert_eq!(e.usd_cents, Some(500));
            assert_eq!(e.message, None, "the creator's note never shows");
            assert_eq!(e.at, "2026-12-11T03:00:00Z");
            assert!(!e.refund && !e.test);
        }
    }

    #[test]
    fn a_cancelled_pledge_is_an_uncounted_refund_note() {
        let (id, d) = patreon("pledge_delete", "members:pledge:delete");
        let e = to_event("patreon", &id, &d, 1_796_700_000).unwrap();
        e.validate().unwrap();
        assert_eq!(e.kind, Kind::Member);
        assert!(e.refund);
        assert_eq!(e.message.as_deref(), Some("Pledge cancelled"));
        assert_eq!(e.usd_cents, None);
        assert_eq!(e.at, rfc3339(1_796_700_000));
        assert_eq!(
            e.platform_id.as_deref(),
            Some("patreon:delete:0b1a2c3d-1111-4a4a-9b9b-000000000001")
        );
    }

    #[test]
    fn only_a_new_patreon_pledge_stays_quiet_after_off_air() {
        let (id, d) = patreon("pledge_create", "members:pledge:create");
        assert!(quiet_after_off_air(&patreon_event(&id, &d, 0).unwrap()));
        let (id, d) = patreon("pledge_delete", "members:pledge:delete");
        assert!(
            !quiet_after_off_air(&patreon_event(&id, &d, 0).unwrap()),
            "a cancellation never alerts anyway"
        );
        assert!(!quiet_after_off_air(&bmac_of("membership")));
        assert!(!quiet_after_off_air(
            &kofi_event("tx1", &fixture("donation"), 0).unwrap()
        ));
    }

    #[test]
    fn a_409_is_off_air_and_a_500_is_for_later() {
        use axum::http::StatusCode;
        let err = |code: StatusCode| {
            Err(castwright_api::ApiError {
                code,
                message: "x".into(),
                data: None,
            })
        };
        assert_eq!(delivery(err(StatusCode::CONFLICT)), Delivery::OffAir);
        assert!(matches!(
            delivery(err(StatusCode::INTERNAL_SERVER_ERROR)),
            Delivery::Later(_)
        ));
        assert!(matches!(
            delivery(err(StatusCode::BAD_REQUEST)),
            Delivery::Dropped(_)
        ));
        assert_eq!(delivery(Ok(json!({}))), Delivery::Kept);
        assert_eq!(delivery(Ok(json!({"duplicate": true}))), Delivery::Repeat);
    }

    #[test]
    fn a_patreon_pledge_in_another_currency_isnt_counted_as_dollars() {
        let (id, mut d) = patreon("pledge_create", "members:pledge:create");
        d["currency"] = "EUR".into();
        assert_eq!(patreon_event(&id, &d, 0).unwrap().usd_cents, None);
        d.as_object_mut().unwrap().remove("currency");
        assert_eq!(patreon_event(&id, &d, 0).unwrap().usd_cents, None);
        d.as_object_mut().unwrap().remove("full_name");
        assert!(patreon_event(&id, &d, 0).unwrap().user.anonymous);
        d["type"] = "members:pledge:update".into();
        assert!(patreon_event(&id, &d, 0).is_err());
    }

    #[test]
    fn the_url_must_be_wss_unless_its_this_machine() {
        let t = |u: &str| {
            let extra: toml::Table = toml::from_str(&format!("[relay]\nurl = \"{u}\"")).unwrap();
            Config::from_extra(&extra)
        };
        assert_eq!(
            t("wss://relay.example.com/engine").0.url.as_deref(),
            Some("wss://relay.example.com/engine")
        );
        assert!(t("ws://127.0.0.1:8790/engine").0.url.is_some());
        assert!(t("ws://localhost:8790/engine").0.url.is_some());
        assert!(t("ws://[::1]:8790/engine").0.url.is_some());
        let (c, p) = t("ws://relay.example.com/engine");
        assert!(c.url.is_none());
        assert_eq!(p.len(), 1);
        assert!(t("https://relay.example.com").0.url.is_none());
        assert!(Config::from_extra(&toml::Table::new()).0.url.is_none());
    }
}

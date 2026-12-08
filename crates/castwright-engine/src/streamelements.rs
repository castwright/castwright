// SPDX-License-Identifier: AGPL-3.0-or-later
//! StreamElements tips as stream events (Phase 2d, #227).
//!
//! The engine connects out to StreamElements' Socket API (socket.io at
//! `realtime.streamelements.com`): no public URL. Engine.IO and socket.io are spoken by hand
//! over the same WebSocket stack the Twitch client uses. The handshake follows whatever
//! version the server opens with: Engine.IO 4 by default, with Engine.IO 3's client-sent
//! pings when [`Config::eio`] is 3.
//!
//! - **Sign-in:** the channel's JWT (or an OAuth2 or overlay token) lives in the keyring as
//!   `<service>/streamelements`, stored with `castwright-engine streamelements-login`. It
//!   follows `CASTWRIGHT_KEYRING_SERVICE`, and `CASTWRIGHT_PLATFORMS=off` leaves it unread.
//! - **What's kept:** `event` messages of type `tip` become `platform: external, kind:
//!   donation`. Everything else SE relays (its copies of Twitch follows, subs, cheers, raids…)
//!   is ignored: EventSub (#217) is the source for those, so nothing counts twice.
//! - **Test events:** SE's "emulate" button sends `event:test`. A test tip is kept with
//!   `test: true`, so it drives the alert box and never reaches the totals.
//! - **Drops:** a new socket after a backoff (1 s, doubling to a minute). A refused token waits
//!   for a new one instead of hammering SE.
//!
//! It runs as its own task on the async runtime; a panic is caught and restarted, and nothing
//! here can reach program output. No token, payload or viewer message is ever logged.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::stream_events::{
    Amount, Kind, MAX_MESSAGE, MAX_NAME, MAX_PLATFORM_ID, Platform, StreamEvent, User,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

/// StreamElements' Socket API.
pub const BASE_URL: &str = "wss://realtime.streamelements.com";

/// Where the token lives under the sign-in service.
pub const KEYRING_ACCOUNT: &str = "streamelements";

// ---------- the token ----------

/// The stored sign-in: how SE should read the token, and the token. Never printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    /// `jwt`, `oauth2` or `apikey` (an overlay token).
    pub method: String,
    pub token: String,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("method", &self.method)
            .field("token", &"…")
            .finish()
    }
}

/// The methods SE's `authenticate` takes.
pub const METHODS: &[&str] = &["jwt", "oauth2", "apikey"];

/// A JWT is three base64url parts, the first a JSON header (`eyJ`). Anything else is taken as
/// an OAuth2 token; overlay tokens need the method named.
pub fn guess_method(token: &str) -> &'static str {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() == 3 && token.starts_with("eyJ") && parts.iter().all(|p| !p.is_empty()) {
        "jwt"
    } else {
        "oauth2"
    }
}

impl Token {
    /// A token with `method`, or the guessed one. Errors never hold the token.
    pub fn new(method: Option<&str>, token: &str) -> Result<Self, String> {
        let token = token.trim();
        if token.is_empty() {
            return Err("no token given".into());
        }
        if token.chars().any(char::is_whitespace) {
            return Err("the token has spaces in it; paste only the token".into());
        }
        let method = match method {
            Some(m) if METHODS.contains(&m) => m,
            Some(m) => return Err(format!("the method is jwt, oauth2 or apikey, not `{m}`")),
            None => guess_method(token),
        };
        Ok(Self {
            method: method.into(),
            token: token.into(),
        })
    }

    /// From the keyring entry: the JSON this module writes, or a bare token.
    fn parse(stored: &str) -> Result<Self, String> {
        match serde_json::from_str::<Token>(stored) {
            Ok(t) => Self::new(Some(&t.method), &t.token),
            Err(_) => Self::new(None, stored),
        }
        .map_err(|e| format!("the stored StreamElements token is unusable ({e}); store it again with `castwright-engine streamelements-login`"))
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
    let v = serde_json::to_string(token).map_err(|e| e.to_string())?;
    crate::secrets::store_sign_in(KEYRING_ACCOUNT, &v)
}

// ---------- mapping ----------

pub(crate) fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub(crate) fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A decimal amount (`3`, `4.5`, `"10.00"`) in millionths. No floats on the way: SE sends
/// `4.1` and means 4.10, not 4.0999….
pub(crate) fn micros(v: &Value) -> Option<u64> {
    let s = match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    if s.contains(['e', 'E']) {
        let f = s.parse::<f64>().ok()?;
        return (f.is_finite() && f > 0.0 && f < 1e12).then(|| (f * 1e6).round() as u64);
    }
    let (whole, frac) = s.split_once('.').unwrap_or((&s, ""));
    if whole.is_empty() && frac.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut f = frac.chars().take(6).collect::<String>();
    while f.len() < 6 {
        f.push('0');
    }
    let m = whole.checked_mul(1_000_000)?.checked_add(f.parse().ok()?)?;
    (m > 0).then_some(m)
}

pub(crate) fn currency(v: &Value) -> Option<String> {
    let c = v.as_str()?.trim().to_uppercase();
    (c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic())).then_some(c)
}

/// What became of one SE message.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    /// A tip, or a test tip (`test: true`).
    Tip(Box<StreamEvent>),
    /// Something SE relays that Castwright reads elsewhere, or doesn't map: its type.
    Ignored(String),
}

/// One SE socket event (`event`, `event:test`) as what the engine keeps. `fallback_currency`
/// is for test tips, which carry none. `now` is the time for an event without its own.
///
/// SE sends two shapes. A live `event` is the activity: `{type, provider, createdAt, _id,
/// data: {username, amount, currency, message, tipId}}`. A test from the emulate button is
/// often the overlay's: `{listener: "tip-latest", event: {name, amount, message}}`. Both are
/// read; only tips are kept.
pub fn to_event(name: &str, p: &Value, fallback_currency: &str, now: &str) -> Seen {
    let test = name == "event:test";
    let (kind, fields, id, at) = if let Some(ty) = p["type"].as_str() {
        (ty.to_string(), &p["data"], &p["_id"], &p["createdAt"])
    } else if let Some(listener) = p["listener"].as_str() {
        let e = &p["event"];
        let ty = match (listener, e["type"].as_str()) {
            ("tip-latest", _) | (_, Some("tip")) => "tip".to_string(),
            (l, _) => l.to_string(),
        };
        (ty, e, &e["_id"], &e["createdAt"])
    } else {
        return Seen::Ignored("unknown".into());
    };
    if kind != "tip" {
        return Seen::Ignored(clip(&kind, 40));
    }
    let Some(micros) = micros(&fields["amount"]) else {
        return Seen::Ignored("tip without an amount".into());
    };
    let currency = currency(&fields["currency"])
        .or_else(|| currency(&json!(fallback_currency)))
        .unwrap_or_else(|| "USD".into());
    let display = text(&fields["displayName"])
        .or_else(|| text(&fields["username"]))
        .or_else(|| text(&fields["name"]))
        .map(|s| clip(&s, MAX_NAME));
    let platform_id = text(id)
        .or_else(|| text(&fields["tipId"]))
        .map(|s| clip(&format!("se:{s}"), MAX_PLATFORM_ID));
    let at = text(at)
        .filter(|a| castwright_core::stream_events::parse_rfc3339(a).is_some())
        .unwrap_or_else(|| now.to_string());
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
        message: text(&fields["message"]).map(|s| clip(&s, MAX_MESSAGE)),
        gifter_total: None,
        gifted: false,
        gift_platform_id: None,
        gift_of: None,
        test,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    }))
}

// ---------- status ----------

/// What `status` says about the client, under `platforms.streamelements`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    /// `starting`, `waiting` (no token, or SE refused it), `connecting`, `live` or `offline`.
    pub state: &'static str,
    /// Whether a token is stored.
    pub signed_in: bool,
    /// Why it's waiting or offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// SE's channel id, once authenticated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Tips kept (test tips not included).
    pub tips: u64,
    /// Test tips from SE's emulate button.
    pub tests: u64,
    /// Events SE relayed that Castwright reads elsewhere (Twitch follows, subs, cheers…).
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

/// Settings. The defaults are StreamElements'; tests point them at a fake.
#[derive(Debug, Clone)]
pub struct Config {
    /// `wss://realtime.streamelements.com`; the socket.io path is added.
    pub base_url: String,
    /// The Engine.IO version to ask for: 4 (socket.io 3+) or 3 (socket.io 2).
    pub eio: u8,
    /// The currency of a test tip, which carries none.
    pub test_currency: String,
    /// First wait after a drop; it doubles up to `backoff_max`.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// A socket that lasted this long resets the backoff.
    pub stable_after: Duration,
    /// How often to look again for a token, or after SE refused one.
    pub wait_ready: Duration,
    /// How long the handshake (open, connect, authenticate) may take.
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
    /// The defaults, with `[streamelements]` from the config: `currency` (test tips') and
    /// `eio` (3 or 4). Unknown values are reported and left at the default.
    pub fn from_extra(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("streamelements").and_then(|v| v.as_table()) else {
            return (c, problems);
        };
        if let Some(v) = t.get("currency") {
            match v.as_str().and_then(|s| currency(&json!(s))) {
                Some(cur) => c.test_currency = cur,
                None => problems.push("[streamelements] currency is a 3-letter code".into()),
            }
        }
        if let Some(v) = t.get("eio") {
            match v.as_integer() {
                Some(3) => c.eio = 3,
                Some(4) => c.eio = 4,
                _ => problems.push("[streamelements] eio is 3 or 4".into()),
            }
        }
        (c, problems)
    }

    /// The socket URL.
    pub fn url(&self) -> String {
        format!(
            "{}/socket.io/?EIO={}&transport=websocket",
            self.base_url.trim_end_matches('/'),
            self.eio
        )
    }
}

/// The client's handle: its status.
#[derive(Clone)]
pub struct StreamElements {
    status: Arc<Mutex<Status>>,
}

impl Default for StreamElements {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamElements {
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
    /// SE refused the token: wait for a new one.
    Refused(String),
}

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
            debug!("StreamElements waiting: {why}");
            let w = ctx.cfg.wait_ready;
            ctx.set(|s| {
                s.state = "waiting";
                s.message = Some(why);
                s.channel = None;
                s.retry_in_ms = Some(w.as_millis() as u64);
            });
            tokio::time::sleep(w)
        };
        let token = match token {
            Ok(Some(t)) => t,
            Ok(None) => {
                ctx.set(|s| s.signed_in = false);
                wait("no StreamElements token (`castwright-engine streamelements-login`)".into())
                    .await;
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
                warn!("StreamElements refused the token: {why}");
                refused = Some(token);
                backoff = ctx.cfg.backoff;
                ctx.set(|s| s.restarts += 1);
                wait(format!("{REFUSED} ({why})")).await;
                continue;
            }
            Ok(End::Dropped(why)) => why,
            Err(e) if e.is_panic() => "the StreamElements client crashed".to_string(),
            Err(e) => e.to_string(),
        };
        if started.elapsed() >= ctx.cfg.stable_after {
            backoff = ctx.cfg.backoff;
        }
        warn!(retry_in = ?backoff, "StreamElements dropped: {why}; tips until the next socket are lost");
        ctx.set(|s| {
            s.state = "offline";
            s.message = Some(why);
            s.channel = None;
            s.restarts += 1;
            s.retry_in_ms = Some(backoff.as_millis() as u64);
        });
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(ctx.cfg.backoff_max);
    }
}

const REFUSED: &str = "StreamElements refused the token; store a new one with `castwright-engine streamelements-login`";

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One Engine.IO packet, as far as the client cares.
#[derive(Debug, PartialEq)]
enum Packet {
    Open {
        ping_interval: Duration,
        ping_timeout: Duration,
    },
    Close,
    Ping(String),
    Pong,
    /// A socket.io `CONNECT` on the default namespace.
    Connected,
    /// A socket.io `CONNECT_ERROR` (v3+) or `ERROR` (v2), or `DISCONNECT`.
    Refused(String),
    /// A socket.io `EVENT`: its name and first argument.
    Event(String, Value),
    Other,
}

fn packet(t: &str) -> Packet {
    let mut chars = t.chars();
    match chars.next() {
        Some('0') => {
            let v: Value = serde_json::from_str(chars.as_str()).unwrap_or(Value::Null);
            let ms = |k: &str, d: u64| Duration::from_millis(v[k].as_u64().unwrap_or(d));
            Packet::Open {
                ping_interval: ms("pingInterval", 25_000),
                ping_timeout: ms("pingTimeout", 20_000),
            }
        }
        Some('1') => Packet::Close,
        Some('2') => Packet::Ping(chars.as_str().to_string()),
        Some('3') => Packet::Pong,
        Some('4') => {
            let rest = chars.as_str();
            let mut sio = rest.chars();
            let ty = sio.next();
            let body = sio.as_str();
            // A namespace other than `/` (`/nsp,…`) isn't ours.
            if body.starts_with('/') {
                return Packet::Other;
            }
            // An event may carry an ack id before its array.
            let body = body.trim_start_matches(|c: char| c.is_ascii_digit());
            match ty {
                Some('0') => Packet::Connected,
                Some('1') => Packet::Refused("StreamElements disconnected the socket".into()),
                Some('4') => {
                    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    let why = v["message"]
                        .as_str()
                        .or(v.as_str())
                        .map(|s| clip(s, 200))
                        .unwrap_or_else(|| "socket.io error".into());
                    Packet::Refused(why)
                }
                Some('2') => match serde_json::from_str::<Value>(body) {
                    Ok(Value::Array(mut a)) if !a.is_empty() => match a.remove(0) {
                        Value::String(name) => {
                            let arg = if a.is_empty() {
                                Value::Null
                            } else {
                                a.remove(0)
                            };
                            Packet::Event(name, arg)
                        }
                        _ => Packet::Other,
                    },
                    _ => Packet::Other,
                },
                _ => Packet::Other,
            }
        }
        _ => Packet::Other,
    }
}

/// The next packet, waiting until `deadline`.
async fn next(ws: &mut Ws, deadline: tokio::time::Instant) -> Result<Packet, String> {
    loop {
        let msg = match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => return Err("StreamElements went quiet (no ping)".into()),
            Ok(None) => return Err("the socket ended".into()),
            Ok(Some(Err(e))) => return Err(format!("StreamElements socket: {e}")),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Text(t) => return Ok(packet(&t)),
            Message::Close(c) => {
                return Err(c.map_or_else(
                    || "StreamElements closed the socket".into(),
                    |c| format!("StreamElements closed the socket ({})", u16::from(c.code)),
                ));
            }
            _ => {}
        }
    }
}

async fn send(ws: &mut Ws, t: String) -> Result<(), String> {
    ws.send(Message::Text(t.into()))
        .await
        .map_err(|e| format!("StreamElements socket: {e}"))
}

/// One socket: open, connect, authenticate, then read until it drops.
async fn session(ctx: Arc<Ctx>, token: Token) -> End {
    match run_session(&ctx, &token).await {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

enum Never {}

async fn run_session(ctx: &Ctx, token: &Token) -> Result<Never, End> {
    let drop = End::Dropped;
    let url = ctx.cfg.url();
    let hs = ctx.cfg.handshake_timeout;
    let (mut ws, _) = tokio::time::timeout(hs, tokio_tungstenite::connect_async(url.as_str()))
        .await
        .map_err(|_| drop("StreamElements didn't answer the socket in time".into()))?
        .map_err(|e| drop(format!("couldn't open the StreamElements socket: {e}")))?;
    let deadline = tokio::time::Instant::now() + hs;

    // Engine.IO open.
    let (ping_interval, ping_timeout) = loop {
        match next(&mut ws, deadline).await.map_err(drop)? {
            Packet::Open {
                ping_interval,
                ping_timeout,
            } => break (ping_interval, ping_timeout),
            Packet::Close => return Err(drop("StreamElements closed the socket".into())),
            _ => {}
        }
    };
    // socket.io: v3+ clients ask for the default namespace; v2 servers connect it themselves.
    if ctx.cfg.eio >= 4 {
        send(&mut ws, "40".into()).await.map_err(drop)?;
    }
    loop {
        match next(&mut ws, deadline).await.map_err(drop)? {
            Packet::Connected => break,
            Packet::Ping(p) => send(&mut ws, format!("3{p}")).await.map_err(drop)?,
            Packet::Refused(why) => return Err(drop(why)),
            Packet::Close => return Err(drop("StreamElements closed the socket".into())),
            _ => {}
        }
    }
    let auth = json!(["authenticate", { "method": token.method, "token": token.token }]);
    send(&mut ws, format!("42{auth}")).await.map_err(drop)?;
    let channel = loop {
        match next(&mut ws, deadline).await.map_err(drop)? {
            Packet::Event(name, v) if name == "authenticated" => {
                break text(&v["channelId"]).map(|c| clip(&c, 64));
            }
            Packet::Event(name, v) if name == "unauthorized" => {
                let why = text(&v["message"])
                    .or_else(|| text(&v))
                    .map(|s| clip(&s, 200))
                    .unwrap_or_else(|| "unauthorized".into());
                return Err(End::Refused(why));
            }
            Packet::Ping(p) => send(&mut ws, format!("3{p}")).await.map_err(drop)?,
            Packet::Refused(why) => return Err(drop(why)),
            Packet::Close => return Err(drop("StreamElements closed the socket".into())),
            _ => {}
        }
    };
    info!("StreamElements tips live");
    ctx.set(|s| {
        s.state = "live";
        s.message = None;
        s.channel = channel;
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
            Packet::Event(name, v) if name == "event" || name == "event:test" => {
                handle(ctx, &name, &v)
            }
            Packet::Event(name, _) if name == "unauthorized" => {
                return Err(End::Refused("the token stopped working".into()));
            }
            Packet::Refused(why) => return Err(drop(why)),
            Packet::Close => return Err(drop("StreamElements closed the socket".into())),
            _ => {}
        }
    }
}

fn handle(ctx: &Ctx, name: &str, v: &Value) {
    let now = castwright_core::stream_events::rfc3339(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    match to_event(name, v, &ctx.cfg.test_currency, &now) {
        Seen::Tip(e) => {
            debug!(test = e.test, "StreamElements tip");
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
            debug!(r#type = %ty, "StreamElements event not kept");
            ctx.set(|s| s.ignored += 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-07T12:00:00Z";

    fn tip(v: Value) -> StreamEvent {
        match to_event("event", &v, "USD", NOW) {
            Seen::Tip(e) => *e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn amounts_are_read_without_floats() {
        assert_eq!(micros(&json!(3)), Some(3_000_000));
        assert_eq!(micros(&json!(4.1)), Some(4_100_000));
        assert_eq!(micros(&json!("10.00")), Some(10_000_000));
        assert_eq!(micros(&json!(0.5)), Some(500_000));
        assert_eq!(micros(&json!(1.2345678)), Some(1_234_567));
        assert_eq!(micros(&json!(1e2)), Some(100_000_000));
        assert_eq!(micros(&json!(0)), None);
        assert_eq!(micros(&json!(-5)), None);
        assert_eq!(micros(&json!("five")), None);
        assert_eq!(micros(&json!(".")), None);
        assert_eq!(micros(&Value::Null), None);
    }

    #[test]
    fn a_tip_keeps_name_amount_currency_and_message() {
        let e = tip(json!({
            "type": "tip", "provider": "twitch", "channel": "c1",
            "createdAt": "2025-05-03T05:02:43.949Z", "_id": "abc",
            "data": {"amount": 4.5, "currency": "brl", "username": "SaraRira",
                     "tipId": "t1", "message": "  hi  "}
        }));
        assert_eq!((e.platform, e.kind), (Platform::External, Kind::Donation));
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 4_500_000,
                currency: "BRL".into()
            })
        );
        assert_eq!(e.usd_cents, None);
        assert_eq!(e.user.display, "SaraRira");
        assert_eq!(e.message.as_deref(), Some("hi"));
        assert_eq!(e.platform_id.as_deref(), Some("se:abc"));
        assert_eq!(e.at, "2025-05-03T05:02:43.949Z");
        assert!(!e.test);
        e.validate().unwrap();
    }

    #[test]
    fn usd_tips_carry_cents_and_odd_fields_fall_back() {
        let e = tip(json!({"type": "tip", "createdAt": "yesterday",
                           "data": {"amount": "12.34", "currency": "USD", "tipId": "t9"}}));
        assert_eq!(e.usd_cents, Some(1234));
        assert_eq!(e.at, NOW, "a time that isn't RFC 3339 is replaced");
        assert_eq!(e.platform_id.as_deref(), Some("se:t9"));
        assert!(e.user.anonymous, "no name: anonymous");
        e.validate().unwrap();
    }

    #[test]
    fn twitch_copies_and_other_types_are_ignored() {
        for ty in [
            "follow",
            "subscriber",
            "cheer",
            "raid",
            "host",
            "redemption",
        ] {
            let v =
                json!({"type": ty, "provider": "twitch", "data": {"amount": 100, "username": "x"}});
            assert_eq!(to_event("event", &v, "USD", NOW), Seen::Ignored(ty.into()));
        }
        assert_eq!(
            to_event("event", &json!({"type": "tip", "data": {}}), "USD", NOW),
            Seen::Ignored("tip without an amount".into())
        );
        assert_eq!(
            to_event("event", &json!("nonsense"), "USD", NOW),
            Seen::Ignored("unknown".into())
        );
    }

    #[test]
    fn test_tips_in_either_shape_are_tests() {
        let listener = json!({"listener": "tip-latest",
                              "event": {"name": "Emulated", "amount": 25, "message": "test"}});
        let Seen::Tip(e) = to_event("event:test", &listener, "EUR", NOW) else {
            panic!()
        };
        assert!(e.test);
        assert_eq!(e.user.display, "Emulated");
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 25_000_000,
                currency: "EUR".into()
            })
        );
        assert_eq!(e.at, NOW);
        let activity =
            json!({"type": "tip", "data": {"amount": 1, "currency": "USD", "username": "x"}});
        let Seen::Tip(e) = to_event("event:test", &activity, "USD", NOW) else {
            panic!()
        };
        assert!(e.test);
        let follow = json!({"listener": "follower-latest", "event": {"name": "x"}});
        assert_eq!(
            to_event("event:test", &follow, "USD", NOW),
            Seen::Ignored("follower-latest".into())
        );
    }

    #[test]
    fn long_text_is_clipped_to_the_models_limits() {
        let long = "y".repeat(5000);
        let e = tip(json!({"type": "tip", "_id": long,
                           "data": {"amount": 1, "currency": "USD", "username": long, "message": long}}));
        e.validate().unwrap();
    }

    #[test]
    fn engine_io_packets_parse() {
        assert_eq!(
            packet(r#"0{"sid":"s","pingInterval":100,"pingTimeout":50}"#),
            Packet::Open {
                ping_interval: Duration::from_millis(100),
                ping_timeout: Duration::from_millis(50)
            }
        );
        assert_eq!(packet("2"), Packet::Ping(String::new()));
        assert_eq!(packet("2probe"), Packet::Ping("probe".into()));
        assert_eq!(packet("40"), Packet::Connected);
        assert_eq!(packet(r#"40{"sid":"x"}"#), Packet::Connected);
        assert_eq!(packet("40/admin,"), Packet::Other);
        assert_eq!(
            packet(r#"42["event",{"type":"tip"}]"#),
            Packet::Event("event".into(), json!({"type": "tip"}))
        );
        assert_eq!(
            packet(r#"4212["authenticated"]"#),
            Packet::Event("authenticated".into(), Value::Null)
        );
        assert_eq!(
            packet(r#"44{"message":"nope"}"#),
            Packet::Refused("nope".into())
        );
        assert_eq!(packet("1"), Packet::Close);
    }

    #[test]
    fn tokens_guess_their_method_and_never_print() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2ln";
        assert_eq!(Token::new(None, jwt).unwrap().method, "jwt");
        assert_eq!(Token::new(None, "abcdef").unwrap().method, "oauth2");
        assert_eq!(
            Token::new(Some("apikey"), "abcdef").unwrap().method,
            "apikey"
        );
        let e = Token::new(Some("basic"), "secret-value").unwrap_err();
        assert!(!e.contains("secret-value"), "{e}");
        assert!(Token::new(None, "  ").is_err());
        assert!(Token::new(None, "two words").is_err());
        let t = Token::new(None, jwt).unwrap();
        assert!(!format!("{t:?}").contains("eyJ"));
        // Stored JSON or a bare token both read back.
        let stored = serde_json::to_string(&t).unwrap();
        assert_eq!(Token::parse(&stored).unwrap(), t);
        assert_eq!(Token::parse(jwt).unwrap(), t);
    }

    #[test]
    fn config_reads_its_table() {
        let extra: toml::Table =
            toml::from_str("[streamelements]\ncurrency = \"cad\"\neio = 3\n").unwrap();
        let (c, problems) = Config::from_extra(&extra);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((c.test_currency.as_str(), c.eio), ("CAD", 3));
        assert_eq!(
            c.url(),
            "wss://realtime.streamelements.com/socket.io/?EIO=3&transport=websocket"
        );
        let extra: toml::Table =
            toml::from_str("[streamelements]\ncurrency = \"dollars\"\neio = 5\n").unwrap();
        let (c, problems) = Config::from_extra(&extra);
        assert_eq!(problems.len(), 2);
        assert_eq!((c.test_currency.as_str(), c.eio), ("USD", 4));
    }
}

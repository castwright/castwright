// SPDX-License-Identifier: AGPL-3.0-or-later
//! `castwright-relay` (#243): a small public service that takes tip webhooks and holds them for
//! the engine.
//!
//! The engine never listens on the internet. Ko-fi, Buy Me a Coffee and Patreon only talk
//! webhooks, so they post here instead, and the engine connects out to the relay.
//!
//! - **In:** `POST /hooks/kofi`, checked against Ko-fi's verification token ([`kofi`]), and
//!   `POST /hooks/bmac`, checked against BMAC's HMAC signature ([`bmac`], #244), and
//!   `POST /hooks/patreon`, checked against Patreon's HMAC-MD5 signature ([`patreon`], #434).
//!   A refused post gets `401` and the log says only "refused".
//! - **Held:** each event is written to a small queue on disk (`queue.json` in the data
//!   folder, replaced atomically) and kept until the engine acks it, or for 24 h.
//!   A redelivered post (same source and transaction id) is taken once, also for 24 h after
//!   the engine acked it.
//! - **Out:** `GET /engine` is a WebSocket for the engine, with `Authorization: Bearer
//!   <engine token>`. The relay sends every held event in order as
//!   `{"type":"event","seq":…,"source":"kofi"|"bmac"|"patreon","id":…,"received_at":…,"data":{…}}`, and the
//!   engine answers `{"type":"ack","seq":…}` once it has it. An event isn't dropped before its
//!   ack, so one that was in flight when the socket dropped comes again on the next one; the
//!   engine de-dups by the source's id. One engine at a time: a new connection replaces the
//!   old, which is closed with code 4000.
//! - **Treats** ([`treats`], #442): the engine also sends the treat menu over the same socket
//!   as `{"type":"menu","menu":{…}}`; the relay answers `{"type":"menu_saved"}` or
//!   `{"type":"menu_refused","why":…}` and serves it at `GET /treats`.
//! - `GET /healthz` says `ok`.
//!
//! No token, payload or viewer message is ever logged.

pub mod bmac;
pub mod kofi;
pub mod patreon;
pub mod treats;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Form, Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};
use tracing::{info, warn};

/// How long an event is held for the engine, and a delivered id remembered.
pub const HOLD: Duration = Duration::from_secs(24 * 60 * 60);

/// The most events held at once; past it the oldest goes.
pub const MAX_HELD: usize = 10_000;

/// The close code a replaced engine connection gets.
pub const CLOSE_REPLACED: u16 = 4000;

/// Compares two secrets without giving away where they differ, or their lengths.
pub fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The relay's settings. The tokens are never printed: `Debug` hides them.
#[derive(Clone)]
pub struct Config {
    /// Where `queue.json` lives.
    pub data_dir: PathBuf,
    /// What the engine sends as `Authorization: Bearer …`.
    pub engine_token: String,
    /// Ko-fi's verification token. Without one, `/hooks/kofi` is `404`.
    pub kofi_token: Option<String>,
    /// Buy Me a Coffee's signing secret. Without one, `/hooks/bmac` is `404`.
    pub bmac_secret: Option<String>,
    /// Patreon's webhook secret. Without one, `/hooks/patreon` is `404`.
    pub patreon_secret: Option<String>,
    /// How long events are held (24 h).
    pub hold: Duration,
    /// How often the engine socket is pinged, to keep proxies from closing it.
    pub ping: Duration,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("data_dir", &self.data_dir)
            .field("engine_token", &"…")
            .field("kofi_token", &self.kofi_token.as_ref().map(|_| "…"))
            .field("bmac_secret", &self.bmac_secret.as_ref().map(|_| "…"))
            .field("patreon_secret", &self.patreon_secret.as_ref().map(|_| "…"))
            .field("hold", &self.hold)
            .field("ping", &self.ping)
            .finish()
    }
}

impl Config {
    pub fn new(data_dir: impl Into<PathBuf>, engine_token: impl Into<String>) -> Self {
        Self {
            data_dir: data_dir.into(),
            engine_token: engine_token.into(),
            kofi_token: None,
            bmac_secret: None,
            patreon_secret: None,
            hold: HOLD,
            ping: Duration::from_secs(30),
        }
    }
}

// ---------- the queue ----------

/// One event waiting for the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Held {
    pub seq: u64,
    /// `kofi`, `bmac` or `patreon`.
    pub source: String,
    /// The source's own id for it (Ko-fi's `kofi_transaction_id`; for BMAC, the event type
    /// and the payment's or membership's id; for Patreon, `create:` or `delete:` and the
    /// member's id).
    pub id: String,
    /// When the relay took it, in seconds since the Unix epoch.
    pub received_at: u64,
    /// The source's fields the engine needs.
    pub data: Value,
}

/// What `add` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New(u64),
    Duplicate,
}

/// The held events, and the ids delivered in the last 24 h, as kept on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Queue {
    next_seq: u64,
    held: VecDeque<Held>,
    /// `source:id` → when it was acked.
    delivered: HashMap<String, u64>,
    #[serde(skip)]
    path: Option<PathBuf>,
    #[serde(skip)]
    hold_secs: u64,
}

fn key(source: &str, id: &str) -> String {
    format!("{source}:{id}")
}

impl Queue {
    /// The queue in `dir`, or a new one. A damaged file is set aside as `queue.json.bad`.
    pub fn open(dir: &Path, hold: Duration) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("queue.json");
        let mut q = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Queue>(&bytes) {
                Ok(q) => q,
                Err(e) => {
                    warn!("the queue file is damaged ({e}); starting a new one");
                    std::fs::rename(&path, dir.join("queue.json.bad"))?;
                    Queue::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Queue::default(),
            Err(e) => return Err(e),
        };
        q.path = Some(path);
        q.hold_secs = hold.as_secs();
        q.next_seq = q
            .next_seq
            .max(q.held.back().map_or(0, |h| h.seq + 1))
            .max(1);
        Ok(q)
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)
    }

    /// Drops what's older than the hold. True if anything went.
    pub fn prune(&mut self, now: u64) -> bool {
        let cutoff = now.saturating_sub(self.hold_secs);
        let before = (self.held.len(), self.delivered.len());
        let expired = self.held.iter().filter(|h| h.received_at < cutoff).count();
        if expired > 0 {
            warn!(
                expired,
                "events the engine never picked up were dropped after the hold"
            );
        }
        self.held.retain(|h| h.received_at >= cutoff);
        self.delivered.retain(|_, at| *at >= cutoff);
        before != (self.held.len(), self.delivered.len())
    }

    /// Holds an event, unless it's held already or was delivered in the last 24 h.
    pub fn add(&mut self, source: &str, id: &str, data: Value, now: u64) -> std::io::Result<Added> {
        self.prune(now);
        let k = key(source, id);
        if self.delivered.contains_key(&k)
            || self.held.iter().any(|h| h.source == source && h.id == id)
        {
            return Ok(Added::Duplicate);
        }
        if self.held.len() >= MAX_HELD {
            warn!("the queue is full; the oldest event was dropped");
            self.held.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.held.push_back(Held {
            seq,
            source: source.into(),
            id: id.into(),
            received_at: now,
            data,
        });
        self.save()?;
        Ok(Added::New(seq))
    }

    /// The held events after `seq`, oldest first.
    pub fn after(&self, seq: u64) -> Vec<Held> {
        self.held.iter().filter(|h| h.seq > seq).cloned().collect()
    }

    /// The engine has event `seq`. False if it wasn't held.
    pub fn ack(&mut self, seq: u64, now: u64) -> std::io::Result<bool> {
        let Some(i) = self.held.iter().position(|h| h.seq == seq) else {
            return Ok(false);
        };
        let h = self.held.remove(i).expect("position is in range");
        self.delivered.insert(key(&h.source, &h.id), now);
        self.prune(now);
        self.save()?;
        Ok(true)
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

// ---------- the service ----------

struct Shared {
    cfg: Config,
    queue: Mutex<Queue>,
    /// The treat menu, as served.
    treats: Mutex<treats::Served>,
    /// Woken when an event is added.
    added: Notify,
    /// Bumped for each engine connection; the older one sees it and closes.
    engine: watch::Sender<u64>,
}

/// A running relay's state. Clone it freely.
#[derive(Clone)]
pub struct Relay {
    shared: Arc<Shared>,
}

impl Relay {
    /// Opens the queue in `cfg.data_dir`.
    pub fn open(cfg: Config) -> std::io::Result<Self> {
        let mut queue = Queue::open(&cfg.data_dir, cfg.hold)?;
        if queue.prune(now()) {
            queue.save()?;
        }
        let served = treats::Served::open(&cfg.data_dir)?;
        Ok(Self {
            shared: Arc::new(Shared {
                cfg,
                queue: Mutex::new(queue),
                treats: Mutex::new(served),
                added: Notify::new(),
                engine: watch::channel(0).0,
            }),
        })
    }

    /// How many events are waiting for the engine.
    pub fn held(&self) -> usize {
        self.shared.queue.lock().unwrap().len()
    }

    /// Holds an event for the engine, as a hook does.
    pub fn add(&self, source: &str, id: &str, data: Value) -> std::io::Result<Added> {
        let added = self
            .shared
            .queue
            .lock()
            .unwrap()
            .add(source, id, data, now())?;
        if matches!(added, Added::New(_)) {
            self.shared.added.notify_waiters();
        }
        Ok(added)
    }

    /// The HTTP service: the hooks, the engine's socket and `/healthz`.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/hooks/kofi", post(kofi_hook))
            .route("/hooks/bmac", post(bmac_hook))
            .route("/hooks/patreon", post(patreon_hook))
            .route("/engine", get(engine_socket))
            .route("/treats", get(treats_page))
            .route("/treats/img/{id}", get(treat_image))
            .with_state(self.clone())
    }
}

async fn kofi_hook(
    State(relay): State<Relay>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(token) = relay.shared.cfg.kofi_token.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match kofi::check(form.get("data").map(String::as_str), token) {
        kofi::Checked::Refused => {
            info!("kofi: refused");
            (StatusCode::UNAUTHORIZED, "refused").into_response()
        }
        kofi::Checked::Bad(why) => {
            info!("kofi: not taken: {why}");
            (StatusCode::BAD_REQUEST, why).into_response()
        }
        kofi::Checked::Kept { id, data } => match relay.add("kofi", &id, data) {
            Ok(Added::New(seq)) => {
                info!(seq, "kofi: held");
                StatusCode::OK.into_response()
            }
            Ok(Added::Duplicate) => {
                info!("kofi: a repeat, already taken");
                StatusCode::OK.into_response()
            }
            Err(e) => {
                warn!("kofi: couldn't write the queue: {e}");
                // Ko-fi tries again later.
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        },
    }
}

async fn bmac_hook(State(relay): State<Relay>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = relay.shared.cfg.bmac_secret.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let signature = headers.get(bmac::SIGNATURE).and_then(|v| v.to_str().ok());
    match bmac::check(&body, signature, secret) {
        bmac::Checked::Refused => {
            info!("bmac: refused");
            (StatusCode::UNAUTHORIZED, "refused").into_response()
        }
        bmac::Checked::Bad(why) => {
            info!("bmac: not taken: {why}");
            (StatusCode::BAD_REQUEST, why).into_response()
        }
        bmac::Checked::Ignored(ty) => {
            info!(%ty, "bmac: not an event the engine shows");
            StatusCode::OK.into_response()
        }
        bmac::Checked::Kept { id, data } => match relay.add("bmac", &id, data) {
            Ok(Added::New(seq)) => {
                info!(seq, "bmac: held");
                StatusCode::OK.into_response()
            }
            Ok(Added::Duplicate) => {
                info!("bmac: a repeat, already taken");
                StatusCode::OK.into_response()
            }
            Err(e) => {
                warn!("bmac: couldn't write the queue: {e}");
                // BMAC tries again later.
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        },
    }
}

async fn patreon_hook(State(relay): State<Relay>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = relay.shared.cfg.patreon_secret.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let header = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let checked = patreon::check(
        &body,
        header(patreon::EVENT),
        header(patreon::SIGNATURE),
        secret,
    );
    match checked {
        patreon::Checked::Refused => {
            info!("patreon: refused");
            (StatusCode::UNAUTHORIZED, "refused").into_response()
        }
        patreon::Checked::Bad(why) => {
            info!("patreon: not taken: {why}");
            (StatusCode::BAD_REQUEST, why).into_response()
        }
        patreon::Checked::Ignored(why) => {
            info!(%why, "patreon: not an event the engine shows");
            StatusCode::OK.into_response()
        }
        patreon::Checked::Kept { id, data } => match relay.add("patreon", &id, data) {
            Ok(Added::New(seq)) => {
                info!(seq, "patreon: held");
                StatusCode::OK.into_response()
            }
            Ok(Added::Duplicate) => {
                info!("patreon: a repeat, already taken");
                StatusCode::OK.into_response()
            }
            Err(e) => {
                warn!("patreon: couldn't write the queue: {e}");
                // Patreon tries again later.
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        },
    }
}

/// Replaces the treat menu, as the engine's `menu` message does.
pub fn set_menu(relay: &Relay, menu: Value) -> Result<(), String> {
    let menu: treats::Menu = serde_json::from_value(menu)
        .map_err(|_| "the menu isn't in the right shape".to_string())?;
    relay.shared.treats.lock().unwrap().replace(menu)
}

const PAGE_CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

async fn treats_page(State(relay): State<Relay>) -> Response {
    let page = relay.shared.treats.lock().unwrap().page.clone();
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, PAGE_CSP),
            (header::CACHE_CONTROL, "no-cache"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        page,
    )
        .into_response()
}

async fn treat_image(State(relay): State<Relay>, UrlPath(id): UrlPath<String>) -> Response {
    let found = relay.shared.treats.lock().unwrap().images.get(&id).cloned();
    match found {
        Some((mime, bytes)) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-cache".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

async fn engine_socket(
    State(relay): State<Relay>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let ok = bearer(&headers).is_some_and(|t| same_secret(t, &relay.shared.cfg.engine_token));
    if !ok {
        info!("engine: refused");
        return (StatusCode::UNAUTHORIZED, "refused").into_response();
    }
    ws.on_upgrade(move |socket| serve_engine(relay, socket))
}

#[derive(Deserialize)]
struct Ack {
    #[serde(rename = "type")]
    ty: String,
    seq: u64,
}

async fn serve_engine(relay: Relay, mut socket: WebSocket) {
    let s = &relay.shared;
    s.engine.send_modify(|g| *g += 1);
    let mine = *s.engine.borrow();
    let mut replaced = s.engine.subscribe();
    info!(held = relay.held(), "engine connected");
    let mut sent = 0u64;
    let mut ping = tokio::time::interval(s.cfg.ping);
    ping.tick().await;
    loop {
        // Listen before looking, so an event added in between still wakes us.
        let added = s.added.notified();
        tokio::pin!(added);
        added.as_mut().enable();
        let fresh = s.queue.lock().unwrap().after(sent);
        for h in fresh {
            let seq = h.seq;
            let mut frame = serde_json::to_value(&h).unwrap_or(Value::Null);
            frame["type"] = json!("event");
            if socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                info!("engine dropped");
                return;
            }
            sent = seq;
        }
        tokio::select! {
            _ = &mut added => {}
            _ = replaced.changed() => {
                if *replaced.borrow() != mine {
                    info!("engine replaced by a newer connection");
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: CLOSE_REPLACED,
                            reason: "replaced".into(),
                        })))
                        .await;
                    return;
                }
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    info!("engine dropped");
                    return;
                }
            }
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    if t.len() <= treats::MAX_MENU_BYTES
                        && let Ok(v) = serde_json::from_str::<Value>(&t)
                        && v["type"] == "menu"
                    {
                        let reply = match set_menu(&relay, v["menu"].clone()) {
                            Ok(()) => {
                                info!("treat menu saved");
                                json!({"type": "menu_saved"})
                            }
                            Err(why) => {
                                info!("treat menu refused: {why}");
                                json!({"type": "menu_refused", "why": why})
                            }
                        };
                        if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                            info!("engine dropped");
                            return;
                        }
                    } else if let Ok(ack) = serde_json::from_str::<Ack>(&t)
                        && ack.ty == "ack"
                    {
                        let r = s.queue.lock().unwrap().ack(ack.seq, now());
                        if let Err(e) = r {
                            warn!("couldn't write the queue: {e}");
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                    info!("engine disconnected");
                    return;
                }
                Some(Ok(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-relay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn same_secret_compares() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "abcd"));
        assert!(!same_secret("", "x"));
    }

    #[test]
    fn the_queue_survives_a_restart_and_takes_an_id_once() {
        let d = dir("restart");
        let mut q = Queue::open(&d, HOLD).unwrap();
        assert_eq!(
            q.add("kofi", "t1", json!({"a": 1}), 1000).unwrap(),
            Added::New(1)
        );
        assert_eq!(
            q.add("kofi", "t1", json!({"a": 1}), 1001).unwrap(),
            Added::Duplicate
        );
        assert_eq!(q.add("kofi", "t2", json!({}), 1002).unwrap(), Added::New(2));
        drop(q);
        let mut q = Queue::open(&d, HOLD).unwrap();
        assert_eq!(q.after(0).iter().map(|h| h.seq).collect::<Vec<_>>(), [1, 2]);
        assert!(q.ack(1, 1003).unwrap());
        assert!(!q.ack(1, 1003).unwrap());
        // Delivered: a redelivery from Ko-fi is still a repeat.
        assert_eq!(
            q.add("kofi", "t1", json!({}), 1004).unwrap(),
            Added::Duplicate
        );
        drop(q);
        let q = Queue::open(&d, HOLD).unwrap();
        assert_eq!(
            q.after(0).iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            ["t2"]
        );
        // New seqs never reuse old ones.
        assert_eq!(q.next_seq, 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn events_go_after_the_hold() {
        let d = dir("hold");
        let mut q = Queue::open(&d, HOLD).unwrap();
        q.add("kofi", "old", json!({}), 1_000).unwrap();
        q.add("kofi", "new", json!({}), 1_000 + HOLD.as_secs() / 2)
            .unwrap();
        q.ack(2, 1_000 + HOLD.as_secs() / 2).unwrap();
        assert!(q.prune(1_001 + HOLD.as_secs()));
        assert!(q.is_empty());
        // `new` was delivered at half the hold: still remembered.
        assert_eq!(
            q.add("kofi", "new", json!({}), 1_001 + HOLD.as_secs())
                .unwrap(),
            Added::Duplicate
        );
        assert!(q.prune(1_000 + 2 * HOLD.as_secs()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_queue_is_set_aside() {
        let d = dir("damaged");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("queue.json"), b"{not json").unwrap();
        let q = Queue::open(&d, HOLD).unwrap();
        assert!(q.is_empty());
        assert!(d.join("queue.json.bad").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Posts a fixture to `/hooks/patreon`'s handler, as Patreon would.
    async fn post_patreon(relay: &Relay, name: &str, event: &str, secret: &str) -> StatusCode {
        let all: Value =
            serde_json::from_str(include_str!("../tests/fixtures/patreon.json")).unwrap();
        let body = serde_json::to_vec(&all[name]).unwrap();
        let mut h = HeaderMap::new();
        h.insert(patreon::EVENT, event.parse().unwrap());
        h.insert(
            patreon::SIGNATURE,
            patreon::sign(&body, secret).parse().unwrap(),
        );
        patreon_hook(State(relay.clone()), h, Bytes::from(body))
            .await
            .status()
    }

    #[tokio::test]
    async fn patreon_posts_are_checked_held_once_and_deleted_apart() {
        let d = dir("patreon");
        let mut cfg = Config::new(&d, "engine-token-engine-token");
        let none = Relay::open(cfg.clone()).unwrap();
        assert_eq!(
            post_patreon(&none, "pledge_create", "members:pledge:create", "s").await,
            StatusCode::NOT_FOUND,
            "no secret, no hook"
        );
        drop(none);
        cfg.patreon_secret = Some("made-up-patreon-webhook-secret".into());
        let relay = Relay::open(cfg).unwrap();
        let ok = "made-up-patreon-webhook-secret";
        // A bad signature is refused and nothing is held.
        assert_eq!(
            post_patreon(&relay, "pledge_create", "members:pledge:create", "wrong").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(relay.held(), 0);
        // A signed create is held.
        assert_eq!(
            post_patreon(&relay, "pledge_create", "members:pledge:create", ok).await,
            StatusCode::OK
        );
        assert_eq!(relay.held(), 1);
        // Patreon's retry, and `members:create` for the same new patron, are repeats.
        for ev in ["members:pledge:create", "members:create"] {
            assert_eq!(
                post_patreon(&relay, "pledge_create", ev, ok).await,
                StatusCode::OK
            );
        }
        assert_eq!(relay.held(), 1, "one new patron, one event");
        // A tier change is answered and dropped.
        assert_eq!(
            post_patreon(&relay, "pledge_create", "members:pledge:update", ok).await,
            StatusCode::OK
        );
        assert_eq!(relay.held(), 1);
        // A delete is its own event, once.
        for _ in 0..2 {
            assert_eq!(
                post_patreon(&relay, "pledge_delete", "members:pledge:delete", ok).await,
                StatusCode::OK
            );
        }
        let held = relay.shared.queue.lock().unwrap().after(0);
        assert_eq!(
            held.iter()
                .map(|h| (h.source.as_str(), h.id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("patreon", "create:0b1a2c3d-1111-4a4a-9b9b-000000000001"),
                ("patreon", "delete:0b1a2c3d-1111-4a4a-9b9b-000000000001"),
            ]
        );
        // Nothing personal reached the disk.
        let disk = std::fs::read_to_string(d.join("queue.json")).unwrap();
        assert!(
            !disk.contains("pat@example.com") && !disk.contains("Main St"),
            "{disk}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn the_treat_menu_is_set_by_the_engine_and_served_locked_down() {
        let d = dir("treats");
        let relay = Relay::open(Config::new(&d, "engine-token-engine-token")).unwrap();
        let page = treats_page(State(relay.clone())).await;
        assert_eq!(page.status(), StatusCode::OK);
        let csp = page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'none'") && csp.contains("form-action 'none'"));
        let menu = json!({
            "title": "Treats for IamMrCupp",
            "inbox": "treats@example.com",
            "apps": [{"app": "doordash", "gift_card_url": "https://example.com/gift"}],
            "items": [{"id": "latte", "app": "doordash", "restaurant": "Corner Coffee",
                       "name": "Latte", "price_cents": 900,
                       "image": {"type": "image/png", "data": "iVBORw0KGgo="}}]
        });
        assert!(
            set_menu(&relay, json!({"title": "x"})).is_err(),
            "wrong shape"
        );
        set_menu(&relay, menu).unwrap();
        let img = treat_image(State(relay.clone()), UrlPath("latte".into())).await;
        assert_eq!(img.status(), StatusCode::OK);
        assert_eq!(img.headers()[header::CONTENT_TYPE], "image/png");
        let none = treat_image(State(relay.clone()), UrlPath("nope".into())).await;
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
        // Kept across a restart, next to the queue.
        drop(relay);
        let again = Relay::open(Config::new(&d, "engine-token-engine-token")).unwrap();
        assert!(
            again
                .shared
                .treats
                .lock()
                .unwrap()
                .page
                .contains("Corner Coffee")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn debug_hides_the_tokens() {
        let mut c = Config::new("/tmp/x", "engine-value");
        c.kofi_token = Some("kofi-value".into());
        c.bmac_secret = Some("bmac-value".into());
        c.patreon_secret = Some("patreon-value".into());
        let s = format!("{c:?}");
        assert!(!s.contains("-value"), "{s}");
    }
}

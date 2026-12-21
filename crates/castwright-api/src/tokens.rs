// SPDX-License-Identifier: AGPL-3.0-or-later
//! Extra API tokens with their own scopes (#233): one per plugin or tool, so none of them
//! needs the all-powerful API token. Each has an id (`[a-z0-9-]`, up to 64), which is also
//! the plugin id `data:write:own` writes under (`plugin.<id>.*`), and a set of scopes
//! ([`crate::scopes`]), never `admin`.
//!
//! - `POST /tokens` {id, scopes: [...], replace?} → `{"id", "scopes", "created_ms",
//!   "token"}`. The only time the secret is ever shown: it isn't kept, only its SHA-256.
//!   An id that's taken is a 409 unless `replace` (which revokes the old secret).
//! - `GET /tokens` and `tokens.list` → `{"tokens": [{id, scopes, created_ms}]}`.
//! - `DELETE /tokens/{id}` and `tokens.revoke` {id} → `{"revoked": id}`. The token stops
//!   working at once, and WebSockets that connected with it are closed.
//!
//! All `admin` only. Creating is HTTP only, on purpose, like `GET /overlay-token`:
//! tungstenite logs every WebSocket frame at TRACE, so a secret sent over `/ws` would end up
//! in a log. After each change every `admin` connection hears `tokens` (the list, no
//! secrets).
//!
//! The engine keeps them in `tokens.json` beside the API token (mode 0600): ids, scopes and
//! hashes, never a secret. Nothing here logs a secret.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::scopes::{self, Scopes};
use crate::{ApiError, AppState, Reply};

/// What the store keeps about one token.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    id: String,
    scopes: Vec<String>,
    /// SHA-256 of the secret, hex.
    hash: String,
    created_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    tokens: Vec<Record>,
}

/// A token a request presented, once found.
#[derive(Debug, Clone)]
pub(crate) struct Found {
    pub id: Arc<str>,
    pub hash: Arc<str>,
    pub scopes: Scopes,
}

/// The extra tokens: in `path` when there is one, else in memory only.
pub(crate) struct TokenStore {
    path: Option<PathBuf>,
    tokens: Mutex<Vec<Record>>,
    /// Managed plugins' tokens, one per start (#235): memory only, never listed.
    minted: Mutex<Vec<Record>>,
    changed: tokio::sync::watch::Sender<u64>,
}

fn hash(secret: &str) -> String {
    sha2::Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `cwt_` and 32 random bytes as hex. The prefix makes a leaked one easy to grep for.
fn generate() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("couldn't make a token: {e}"),
        )
    })?;
    Ok(format!(
        "cwt_{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl TokenStore {
    /// Reads `path` if it's there. A file that can't be read leaves the store empty (no extra
    /// token works) and says why in the log.
    pub(crate) fn open(path: Option<PathBuf>) -> Self {
        let tokens = path
            .as_deref()
            .and_then(|p| match std::fs::read_to_string(p) {
                Ok(text) => match serde_json::from_str::<File>(&text) {
                    Ok(f) => Some(f.tokens),
                    Err(e) => {
                        tracing::warn!(file = %p.display(), "tokens: can't read the file, so no extra token works: {e}");
                        None
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    tracing::warn!(file = %p.display(), "tokens: can't read the file, so no extra token works: {e}");
                    None
                }
            })
            .unwrap_or_default();
        Self {
            path,
            tokens: Mutex::new(tokens),
            minted: Mutex::default(),
            changed: tokio::sync::watch::channel(0).0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Record>> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn minted(&self) -> std::sync::MutexGuard<'_, Vec<Record>> {
        self.minted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The token `secret` is, if it's one of these.
    pub(crate) fn find(&self, secret: &str) -> Option<Found> {
        let h = hash(secret);
        let found = |tokens: &[Record]| {
            tokens
                .iter()
                .find(|r| crate::auth::same(&r.hash, &h))
                .map(|r| Found {
                    id: Arc::from(r.id.as_str()),
                    hash: Arc::from(r.hash.as_str()),
                    scopes: Scopes::of(r.scopes.iter().cloned()),
                })
        };
        found(&self.lock()).or_else(|| found(&self.minted()))
    }

    /// The extra token (not a managed plugin's per-start one) for plugin `id`: the one
    /// called `id`, or else the one called after its old or new id
    /// ([`castwright_core::plugins::RENAMED`]), so a `duplexchat` token serves chatwright.
    pub(crate) fn id_for(&self, id: &str) -> Option<String> {
        let tokens = self.lock();
        tokens
            .iter()
            .find(|r| r.id == id)
            .or_else(|| {
                tokens
                    .iter()
                    .find(|r| castwright_core::plugins::same_plugin(&r.id, id))
            })
            .map(|r| r.id.clone())
    }

    /// Whether the token `id` with hash `hash` still works.
    pub(crate) fn current(&self, id: &str, hash: &str) -> bool {
        let is = |r: &Record| r.id == id && r.hash == hash;
        self.lock().iter().any(is) || self.minted().iter().any(is)
    }

    /// A managed plugin's token for one start (#235): in memory only, replacing the one
    /// before. Scopes that aren't scopes (or are `admin`) are dropped. Returns the secret.
    pub(crate) fn mint(&self, id: &str, wanted: &[String]) -> Result<String, ApiError> {
        if !valid_id(id) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("`{id}` isn't a token id"),
            ));
        }
        let mut held: Vec<String> = wanted
            .iter()
            .filter(|s| *s != scopes::ADMIN && scopes::valid(s))
            .cloned()
            .collect();
        held.sort();
        held.dedup();
        let secret = generate()?;
        let record = Record {
            id: id.to_string(),
            scopes: held,
            hash: hash(&secret),
            created_ms: now_ms(),
        };
        {
            let mut minted = self.minted();
            minted.retain(|r| r.id != id);
            minted.push(record);
        }
        // A replaced one's sockets hang up.
        self.changed.send_modify(|n| *n += 1);
        Ok(secret)
    }

    /// Revokes a managed plugin's token, if it has one.
    pub(crate) fn unmint(&self, id: &str) {
        let had = {
            let mut minted = self.minted();
            let before = minted.len();
            minted.retain(|r| r.id != id);
            minted.len() != before
        };
        if had {
            self.changed.send_modify(|n| *n += 1);
        }
    }

    /// Wakes when a token is made, replaced or revoked.
    pub(crate) fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn listing(tokens: &[Record]) -> serde_json::Value {
        let list: Vec<_> = tokens
            .iter()
            .map(|r| serde_json::json!({ "id": r.id, "scopes": r.scopes, "created_ms": r.created_ms }))
            .collect();
        serde_json::json!({ "tokens": list })
    }

    pub(crate) fn list(&self) -> serde_json::Value {
        Self::listing(&self.lock())
    }

    /// Writes `tokens` to the file (mode 0600) through a temporary file beside it.
    fn save(&self, tokens: &[Record]) -> Result<(), ApiError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let fail = |e: std::io::Error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("couldn't save the tokens to {}: {e}", path.display()),
            )
        };
        let text = serde_json::to_string_pretty(&File {
            tokens: tokens.to_vec(),
        })
        .map_err(|e| fail(std::io::Error::other(e)))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        let tmp = path.with_extension("new");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp).map_err(fail)?;
        std::io::Write::write_all(&mut f, text.as_bytes()).map_err(fail)?;
        f.sync_all().map_err(fail)?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(fail)
    }

    /// Makes a token; returns its listing plus the secret, the one time it's shown.
    pub(crate) fn create(&self, req: CreateParams) -> Reply {
        let bad = |m: String| ApiError::new(StatusCode::BAD_REQUEST, m);
        if !valid_id(&req.id) {
            return Err(bad(format!(
                "`{}` isn't a token id: use a-z, 0-9 and -, up to 64",
                req.id
            )));
        }
        if req.scopes.is_empty() {
            return Err(bad("a token needs at least one scope".into()));
        }
        for s in &req.scopes {
            if s == scopes::ADMIN {
                return Err(bad(
                    "an extra token can't be `admin`; that's the API token".into()
                ));
            }
            if !scopes::valid(s) {
                return Err(bad(format!("no scope `{s}`")));
            }
        }
        let mut scopes = req.scopes;
        scopes.sort();
        scopes.dedup();
        let secret = generate()?;
        let record = Record {
            id: req.id,
            scopes,
            hash: hash(&secret),
            created_ms: now_ms(),
        };
        let mut tokens = self.lock();
        let mut next = tokens.clone();
        match next.iter().position(|r| r.id == record.id) {
            Some(_) if !req.replace => {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    format!(
                        "there's already a token `{}`; send `replace: true` to make a new one",
                        record.id
                    ),
                ));
            }
            Some(i) => next[i] = record.clone(),
            None => next.push(record.clone()),
        }
        // Kept first, adopted second: a token that couldn't be saved never works.
        self.save(&next)?;
        *tokens = next;
        drop(tokens);
        self.changed.send_modify(|n| *n += 1);
        tracing::info!(id = %record.id, scopes = ?record.scopes, "token made");
        Ok(serde_json::json!({
            "id": record.id,
            "scopes": record.scopes,
            "created_ms": record.created_ms,
            "token": secret,
        }))
    }

    pub(crate) fn revoke(&self, id: &str) -> Reply {
        let mut tokens = self.lock();
        let next: Vec<Record> = tokens.iter().filter(|r| r.id != id).cloned().collect();
        if next.len() == tokens.len() {
            return Err(ApiError::not_found(format!("no token `{id}`")));
        }
        self.save(&next)?;
        *tokens = next;
        drop(tokens);
        self.changed.send_modify(|n| *n += 1);
        tracing::info!(id, "token revoked");
        Ok(serde_json::json!({ "revoked": id }))
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateParams {
    id: String,
    scopes: Vec<String>,
    #[serde(default)]
    replace: bool,
}

impl AppState {
    pub(crate) fn tokens_list(&self) -> Reply {
        Ok(self.tokens.list())
    }

    pub(crate) fn tokens_create(&self, req: CreateParams) -> Reply {
        let r = self.tokens.create(req)?;
        self.emit("tokens", self.tokens.list());
        Ok(r)
    }

    pub(crate) fn tokens_revoke(&self, id: &str) -> Reply {
        let r = self.tokens.revoke(id)?;
        self.emit("tokens", self.tokens.list());
        Ok(r)
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::{delete, get};
    axum::Router::new()
        .route(
            "/tokens",
            get(|State(s): State<AppState>| async move { s.tokens_list().map(Json) }).post(
                |State(s): State<AppState>, Json(req): Json<CreateParams>| async move {
                    s.tokens_create(req).map(Json)
                },
            ),
        )
        .route(
            "/tokens/{id}",
            delete(
                |State(s): State<AppState>, Path(id): Path<String>| async move {
                    s.tokens_revoke(&id).map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(id: &str, scopes: &[&str]) -> CreateParams {
        CreateParams {
            id: id.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            replace: false,
        }
    }

    #[test]
    fn tokens_are_kept_hashed_and_privately() {
        let dir = std::env::temp_dir().join(format!("cw-tokens-{}", std::process::id()));
        let path = dir.join("tokens.json");
        let store = TokenStore::open(Some(path.clone()));
        let made = store
            .create(params("duplexchat", &["state:read", "data:write:own"]))
            .unwrap();
        let secret = made["token"].as_str().unwrap().to_string();
        assert!(secret.starts_with("cwt_") && secret.len() == 68, "{secret}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&secret), "the secret isn't on disk");
        assert!(text.contains(&hash(&secret)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(
            !store.list().to_string().contains(&secret),
            "nor in the list"
        );

        let again = TokenStore::open(Some(path.clone()));
        let found = again.find(&secret).expect("kept across starts");
        assert_eq!(&*found.id, "duplexchat");
        assert!(found.scopes.allow("data:write:own"));
        assert!(again.find("cwt_nope").is_none());

        again.revoke("duplexchat").unwrap();
        assert!(again.find(&secret).is_none());
        assert!(TokenStore::open(Some(path)).find(&secret).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_requests_are_refused() {
        let store = TokenStore::open(None);
        let code = |r: Reply| r.unwrap_err().code.as_u16();
        assert_eq!(code(store.create(params("Dup Chat", &["state:read"]))), 400);
        assert_eq!(code(store.create(params("x", &[]))), 400);
        assert_eq!(code(store.create(params("x", &["admin"]))), 400);
        assert_eq!(code(store.create(params("x", &["state:write"]))), 400);
        store.create(params("x", &["state:read"])).unwrap();
        assert_eq!(code(store.create(params("x", &["state:read"]))), 409);
        assert_eq!(code(store.revoke("y")), 404);
    }

    #[test]
    fn minted_tokens_stay_in_memory_and_out_of_the_list() {
        let dir = std::env::temp_dir().join(format!("cw-minted-{}", std::process::id()));
        let path = dir.join("tokens.json");
        let store = TokenStore::open(Some(path.clone()));
        let scopes = vec!["state:read".to_string(), "admin".into(), "nope".into()];
        let a = store.mint("echo", &scopes).unwrap();
        let found = store.find(&a).unwrap();
        assert_eq!(&*found.id, "echo");
        assert!(found.scopes.allow("state:read") && !found.scopes.is_admin());
        assert!(store.current("echo", &found.hash));
        assert!(!path.exists(), "never written down");
        assert_eq!(store.list(), serde_json::json!({ "tokens": [] }));
        // The next start's replaces it.
        let b = store.mint("echo", &scopes).unwrap();
        assert!(store.find(&a).is_none() && store.find(&b).is_some());
        assert!(!store.current("echo", &found.hash));
        store.unmint("echo");
        assert!(store.find(&b).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_revokes_the_old_secret() {
        let store = TokenStore::open(None);
        let old = store.create(params("x", &["state:read"])).unwrap();
        let mut p = params("x", &["events:read"]);
        p.replace = true;
        let new = store.create(p).unwrap();
        assert!(store.find(old["token"].as_str().unwrap()).is_none());
        let f = store.find(new["token"].as_str().unwrap()).unwrap();
        assert!(f.scopes.allow("events:read") && !f.scopes.allow("state:read"));
    }
}

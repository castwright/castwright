// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream keys. Config files only ever hold a reference (`stream_key_ref`); the key itself
//! lives in the system keyring (Secret Service on Linux, Keychain on macOS) or, for tests and
//! CI, an environment variable.
//!
//! - `keyring:<service>/<account>` — e.g. `keyring:castwright/twitch`
//! - `env:<VAR>`
//!
//! Store a key with `castwright-engine set-stream-key <account>` (reads it from stdin).
//!
//! Platform sign-ins (Twitch's and YouTube's refresh tokens) also live in the keyring, under
//! the service [`SignIns::service`]: `castwright`, unless `CASTWRIGHT_KEYRING_SERVICE` names
//! another one, so a test engine never reads or rotates the show engine's sign-in
//! (castwright/castwright#276). `CASTWRIGHT_PLATFORMS=off` leaves sign-ins out entirely: no
//! read, no write. Stream keys aren't sign-ins: a `stream_key_ref` names its own service, and
//! `set-stream-key` always stores under `castwright`.

use std::sync::{Arc, RwLock, mpsc};
use std::time::Duration;

/// The keyring service sign-ins and stream keys use unless told otherwise.
pub const DEFAULT_SERVICE: &str = "castwright";

/// Where platform sign-ins live, from `CASTWRIGHT_KEYRING_SERVICE` and `CASTWRIGHT_PLATFORMS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIns {
    /// The keyring service sign-ins are read from and written to.
    pub service: String,
    /// `CASTWRIGHT_PLATFORMS=off`: no sign-in is read or written, and the Twitch and YouTube
    /// readers don't start.
    pub platforms_off: bool,
}

impl Default for SignIns {
    fn default() -> Self {
        Self {
            service: DEFAULT_SERVICE.into(),
            platforms_off: false,
        }
    }
}

impl SignIns {
    /// From the two variables' values. A service name can't be empty or hold a `/`;
    /// `CASTWRIGHT_PLATFORMS` takes `on` or `off`.
    pub fn from_vars(service: Option<&str>, platforms: Option<&str>) -> Result<Self, String> {
        let service = match service.map(str::trim) {
            None => DEFAULT_SERVICE.to_string(),
            Some("") => {
                return Err(
                    "CASTWRIGHT_KEYRING_SERVICE is empty: give a service name, or unset it".into(),
                );
            }
            Some(s) if s.contains('/') => {
                return Err(format!("CASTWRIGHT_KEYRING_SERVICE `{s}` can't hold a `/`"));
            }
            Some(s) => s.to_string(),
        };
        let platforms_off = match platforms.map(|p| p.trim().to_ascii_lowercase()).as_deref() {
            None | Some("" | "on") => false,
            Some("off") => true,
            Some(p) => return Err(format!("CASTWRIGHT_PLATFORMS is `on` or `off`, not `{p}`")),
        };
        Ok(Self {
            service,
            platforms_off,
        })
    }

    /// From the environment.
    pub fn from_env() -> Result<Self, String> {
        let var = |k| std::env::var(k).ok();
        Self::from_vars(
            var("CASTWRIGHT_KEYRING_SERVICE").as_deref(),
            var("CASTWRIGHT_PLATFORMS").as_deref(),
        )
    }

    /// Whether `CASTWRIGHT_KEYRING_SERVICE` moved sign-ins off the default service. Then the
    /// Twitch client ID comes only from the config.
    pub fn overridden(&self) -> bool {
        self.service != DEFAULT_SERVICE
    }
}

/// What a sign-in read or write says with `CASTWRIGHT_PLATFORMS=off`.
pub const PLATFORMS_OFF: &str = "Twitch, YouTube, StreamElements and Streamlabs are off on this engine (CASTWRIGHT_PLATFORMS=off)";

/// Where keyring entries are read and written: the system keyring, or a test's own.
pub trait Store: Send + Sync {
    /// `Ok(None)` when there's no such entry.
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String>;
}

/// The system keyring: Secret Service on Linux, Keychain on macOS.
pub struct SystemKeyring;

impl Store for SystemKeyring {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let (service, account) = (service.to_string(), account.to_string());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = keyring::Entry::new(&service, &account).and_then(|e| e.get_password());
            let _ = tx.send(r);
        });
        match rx.recv_timeout(KEYRING_TIMEOUT) {
            Ok(Ok(key)) => Ok(Some(key)),
            Ok(Err(keyring::Error::NoEntry)) => Ok(None),
            Ok(Err(e)) => Err(format!("keyring: {e}")),
            Err(_) => Err("the keyring didn't answer — it's probably locked (look for an unlock prompt on the desktop)".into()),
        }
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(service, account)
            .and_then(|e| e.set_password(value))
            .map_err(|e| format!("keyring: {e}"))
    }
}

/// A keyring in memory, logging every read and write: what tests use instead of the system's.
#[doc(hidden)]
#[derive(Default)]
pub struct MemoryStore {
    entries: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
    log: std::sync::Mutex<Vec<(&'static str, String, String)>>,
}

impl MemoryStore {
    /// Put an entry in without logging it.
    pub fn seed(&self, service: &str, account: &str, value: &str) {
        self.entries
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
    }

    /// The entry, without logging it.
    pub fn peek(&self, service: &str, account: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(&(service.into(), account.into()))
            .cloned()
    }

    /// Every `("get" | "set", service, account)` so far, in order.
    pub fn log(&self) -> Vec<(&'static str, String, String)> {
        self.log.lock().unwrap().clone()
    }
}

impl Store for MemoryStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        self.log
            .lock()
            .unwrap()
            .push(("get", service.into(), account.into()));
        Ok(self.peek(service, account))
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(("set", service.into(), account.into()));
        self.seed(service, account, value);
        Ok(())
    }
}

static STORE: RwLock<Option<Arc<dyn Store>>> = RwLock::new(None);
static SIGN_INS: RwLock<Option<SignIns>> = RwLock::new(None);

fn store_backend() -> Arc<dyn Store> {
    STORE.read().unwrap().clone().unwrap_or_else(default_store)
}

#[cfg(not(test))]
fn default_store() -> Arc<dyn Store> {
    Arc::new(SystemKeyring)
}

/// Unit tests never reach the system keyring: an empty one in memory each time.
#[cfg(test)]
fn default_store() -> Arc<dyn Store> {
    Arc::new(MemoryStore::default())
}

/// Read and write keyring entries through `store` from now on. For tests: nothing then
/// reaches the system keyring.
#[doc(hidden)]
pub fn use_store(store: Arc<dyn Store>) {
    *STORE.write().unwrap() = Some(store);
}

/// The sign-in settings: those given to [`use_sign_ins`], else the environment's. A bad value
/// falls back to the safest reading, platforms off; the engine checks at start and refuses.
pub fn sign_ins() -> SignIns {
    if let Some(s) = SIGN_INS.read().unwrap().clone() {
        return s;
    }
    let s = SignIns::from_env().unwrap_or(SignIns {
        service: String::new(),
        platforms_off: true,
    });
    SIGN_INS.write().unwrap().get_or_insert(s).clone()
}

/// Use `s` instead of the environment's settings. The engine sets them once at start; tests
/// set their own.
pub fn use_sign_ins(s: SignIns) {
    *SIGN_INS.write().unwrap() = Some(s);
}

/// Where sign-in `account` lives, as a reference: `keyring:<service>/<account>`.
pub fn sign_in_ref(account: &str) -> String {
    format!("keyring:{}/{account}", sign_ins().service)
}

/// The stored sign-in `account` (`twitch-oauth`, `youtube-oauth`): `Ok(None)` when there's
/// none, an error when platforms are off or the keyring can't say.
pub fn load_sign_in(account: &str) -> Result<Option<String>, String> {
    let s = sign_ins();
    if s.platforms_off {
        return Err(PLATFORMS_OFF.into());
    }
    store_backend().get(&s.service, account)
}

/// Keep sign-in `account`, under the sign-in service.
pub fn store_sign_in(account: &str, value: &str) -> Result<(), String> {
    let s = sign_ins();
    if s.platforms_off {
        return Err(PLATFORMS_OFF.into());
    }
    store_backend().set(&s.service, account, value)
}

/// How long a keyring lookup may take. A locked keyring prompts for its password on the
/// desktop; we don't wait on a dialog nobody may be looking at.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRef<'a> {
    Keyring { service: &'a str, account: &'a str },
    Env(&'a str),
}

pub fn parse(reference: &str) -> Result<KeyRef<'_>, String> {
    if let Some(var) = reference.strip_prefix("env:") {
        return (!var.is_empty())
            .then_some(KeyRef::Env(var))
            .ok_or_else(|| "empty env: reference".into());
    }
    if let Some(rest) = reference.strip_prefix("keyring:") {
        return match rest.split_once('/') {
            Some((service, account)) if !service.is_empty() && !account.is_empty() => {
                Ok(KeyRef::Keyring { service, account })
            }
            _ => Err(format!("`{reference}`: use keyring:<service>/<account>")),
        };
    }
    Err(format!(
        "unknown stream key reference `{reference}` (use keyring:… or env:…)"
    ))
}

/// Resolve a reference to the key. Errors say what to do, never what the key is.
pub fn resolve(reference: &str) -> Result<String, String> {
    match parse(reference)? {
        KeyRef::Env(var) => {
            std::env::var(var).map_err(|_| format!("stream key variable {var} isn't set"))
        }
        KeyRef::Keyring { service, account } => match store_backend().get(service, account)? {
            Some(key) => Ok(key),
            None => Err(format!(
                "no stream key `{reference}` in the keyring — store it with `castwright-engine set-stream-key {}`",
                reference.rsplit('/').next().unwrap_or_default()
            )),
        },
    }
}

/// The secret a reference names: `Ok(None)` when there's no such keyring entry or variable.
/// For secrets that aren't stream keys (a radio output's source password, #857), whose
/// errors say what to store where.
pub fn lookup(reference: &str) -> Result<Option<String>, String> {
    match parse(reference)? {
        KeyRef::Env(var) => Ok(std::env::var(var).ok()),
        KeyRef::Keyring { service, account } => store_backend().get(service, account),
    }
}

/// Keep `value` as `account` under the sign-in service ([`SignIns::service`]), whether or not
/// platforms are off: for secrets that follow `CASTWRIGHT_KEYRING_SERVICE` but aren't platform
/// sign-ins, like a radio output's source password (#857).
pub fn store_under_service(account: &str, value: &str) -> Result<(), String> {
    store_backend().set(&sign_ins().service, account, value)
}

/// Store a key under `keyring:castwright/<account>`.
pub fn store(account: &str, key: &str) -> Result<(), String> {
    store_backend().set(DEFAULT_SERVICE, account, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_parse() {
        assert_eq!(
            parse("keyring:castwright/twitch"),
            Ok(KeyRef::Keyring {
                service: "castwright",
                account: "twitch"
            })
        );
        assert_eq!(parse("env:TWITCH_KEY"), Ok(KeyRef::Env("TWITCH_KEY")));
        assert!(parse("keyring:castwright").is_err());
        assert!(parse("keyring:/twitch").is_err());
        assert!(parse("env:").is_err());
        assert!(
            parse("plaintext-key-oops")
                .unwrap_err()
                .contains("unknown stream key reference")
        );
    }

    /// Against the empty in-memory keyring unit tests get.
    #[test]
    fn a_missing_keyring_entry_says_how_to_store_it() {
        let e = resolve("keyring:castwright/cw-test-definitely-missing").unwrap_err();
        assert!(
            e.contains("set-stream-key cw-test-definitely-missing"),
            "{e}"
        );
    }

    #[test]
    fn sign_in_settings_parse() {
        assert_eq!(SignIns::from_vars(None, None), Ok(SignIns::default()));
        assert!(!SignIns::default().overridden());
        let s = SignIns::from_vars(Some(" castwright-test "), Some("on")).unwrap();
        assert_eq!(s.service, "castwright-test");
        assert!(s.overridden() && !s.platforms_off);
        assert!(SignIns::from_vars(None, Some("OFF")).unwrap().platforms_off);
        assert!(SignIns::from_vars(Some(""), None).is_err());
        assert!(SignIns::from_vars(Some("a/b"), None).is_err());
        assert!(
            SignIns::from_vars(None, Some("no"))
                .unwrap_err()
                .contains("`on` or `off`")
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn env_keys_resolve_and_missing_ones_explain() {
        // SAFETY: single-threaded test setup of a variable no other test reads.
        unsafe { std::env::set_var("CW_TEST_SECRETS_KEY", "live_abc") };
        assert_eq!(resolve("env:CW_TEST_SECRETS_KEY").unwrap(), "live_abc");
        let e = resolve("env:CW_TEST_SECRETS_MISSING").unwrap_err();
        assert!(e.contains("isn't set") && !e.contains("live_"), "{e}");
    }
}

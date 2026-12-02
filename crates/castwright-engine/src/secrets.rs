// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream keys. Config files only ever hold a reference (`stream_key_ref`); the key itself
//! lives in the system keyring (Secret Service on Linux, Keychain on macOS) or, for tests and
//! CI, an environment variable.
//!
//! - `keyring:<service>/<account>` — e.g. `keyring:castwright/twitch`
//! - `env:<VAR>`
//!
//! Store a key with `castwright-engine set-stream-key <account>` (reads it from stdin).

use std::sync::mpsc;
use std::time::Duration;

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
        KeyRef::Keyring { service, account } => {
            let (service, account) = (service.to_string(), account.to_string());
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let r = keyring::Entry::new(&service, &account).and_then(|e| e.get_password());
                let _ = tx.send(r);
            });
            match rx.recv_timeout(KEYRING_TIMEOUT) {
                Ok(Ok(key)) => Ok(key),
                Ok(Err(keyring::Error::NoEntry)) => Err(format!(
                    "no stream key `{reference}` in the keyring — store it with `castwright-engine set-stream-key {}`",
                    reference.rsplit('/').next().unwrap_or_default()
                )),
                Ok(Err(e)) => Err(format!("keyring: {e}")),
                Err(_) => Err("the keyring didn't answer — it's probably locked (look for an unlock prompt on the desktop)".into()),
            }
        }
    }
}

/// Store a key under `keyring:castwright/<account>`.
pub fn store(account: &str, key: &str) -> Result<(), String> {
    keyring::Entry::new("castwright", account)
        .and_then(|e| e.set_password(key))
        .map_err(|e| format!("keyring: {e}"))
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

    /// Needs a session keyring (Secret Service / Keychain): `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_missing_keyring_entry_says_how_to_store_it() {
        let e = resolve("keyring:castwright/cw-test-definitely-missing").unwrap_err();
        assert!(
            e.contains("set-stream-key cw-test-definitely-missing"),
            "{e}"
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

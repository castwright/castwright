// SPDX-License-Identifier: AGPL-3.0-or-later
//! Platform sign-in started from the API (castwright/castwright#270): the engine side of
//! [`castwright_api::accounts`].
//!
//! Twitch runs the same device-code flow as `castwright-engine twitch-login` ([`twitch`]): the
//! engine asks Twitch for a code, hands the desk what to show, polls on a thread of its own and
//! stores the refresh token in the keyring. Then [`Platforms::twitch_signed_in`] drops the old
//! session, so stream info, EventSub and the counts all move to the new sign-in without a
//! restart. The client ID comes from the config's `[twitch] client_id`, else from the stored
//! sign-in; never from the caller. No token reaches a reply, an event or the log.
//!
//! YouTube isn't offered yet: `youtube-login` is Google's loopback flow, which only works on
//! the engine's own machine (castwright/castwright#270 discussion).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use castwright_api::accounts::{AccountError, Progress};
use serde_json::{Value, json};

use crate::stream_info::Platforms;
use crate::twitch;

/// Where the client ID comes from: the config, else the stored sign-in.
pub type ClientId = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Keeps a new sign-in: the keyring in the engine, a test's own store in tests.
pub type Keep = Arc<dyn Fn(&twitch::Credentials) -> Result<(), String> + Send + Sync>;

/// One waiting sign-in.
struct Flow {
    id: u64,
    cancel: Arc<AtomicBool>,
    code: twitch::DeviceCode,
}

pub struct Accounts {
    platforms: Arc<Platforms>,
    endpoints: twitch::Endpoints,
    client_id: ClientId,
    keep: Keep,
    flows: Arc<Mutex<HashMap<&'static str, Flow>>>,
    next: Mutex<u64>,
    /// `CASTWRIGHT_PLATFORMS=off` (#276): every sign-in is refused.
    off: bool,
}

impl Accounts {
    /// The engine's: Twitch itself, the keyring.
    pub fn new(platforms: Arc<Platforms>, config_client_id: Option<String>) -> Self {
        Self::with(
            platforms,
            twitch::Endpoints::default(),
            Arc::new(move || {
                // With CASTWRIGHT_KEYRING_SERVICE, only the config's (#276).
                config_client_id.clone().or_else(|| {
                    (!crate::secrets::sign_ins().overridden())
                        .then(twitch::stored_client_id)
                        .flatten()
                })
            }),
            Arc::new(|c| {
                crate::secrets::store_sign_in(
                    twitch::KEYRING_ACCOUNT,
                    &serde_json::to_string(c).map_err(|e| e.to_string())?,
                )
            }),
        )
    }

    /// Against `endpoints`, keeping sign-ins with `keep`. Tests use this.
    pub fn with(
        platforms: Arc<Platforms>,
        endpoints: twitch::Endpoints,
        client_id: ClientId,
        keep: Keep,
    ) -> Self {
        Self {
            platforms,
            endpoints,
            client_id,
            keep,
            flows: Arc::default(),
            next: Mutex::new(0),
            off: false,
        }
    }

    /// Refuse every sign-in: Twitch and YouTube are off on this engine.
    pub fn with_platforms_off(mut self, off: bool) -> Self {
        self.off = off;
        self
    }

    /// The config's `[twitch] client_id`, if it has one.
    pub fn config_client_id(extra: &toml::Table) -> Option<String> {
        extra
            .get("twitch")?
            .get("client_id")?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    fn waiting(code: &twitch::DeviceCode) -> Value {
        json!({
            "platform": "twitch",
            "state": "waiting",
            "user_code": code.user_code,
            "verification_uri": code.verification_uri,
            "expires_in": code.expires_in().as_secs(),
            "message": format!("open {} and enter {}", code.verification_uri, code.user_code),
        })
    }

    fn twitch_sign_in(&self, progress: Progress) -> Result<Value, AccountError> {
        if let Some(f) = self.flows.lock().unwrap().get("twitch")
            && f.code.expires_in().as_secs() > 0
        {
            // Already waiting: every desk shows the same code.
            return Ok(Self::waiting(&f.code));
        }
        let client_id = (self.client_id)().ok_or_else(|| {
            AccountError::Refused(
                "no Twitch client ID: add `[twitch] client_id = \"…\"` to the config, or run `castwright-engine twitch-login <client-id>` once".into(),
            )
        })?;
        let code =
            twitch::start_login(&self.endpoints, &client_id).map_err(AccountError::Platform)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let id = {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            *n
        };
        {
            let mut flows = self.flows.lock().unwrap();
            if let Some(old) = flows.insert(
                "twitch",
                Flow {
                    id,
                    cancel: cancel.clone(),
                    code: code.clone(),
                },
            ) {
                old.cancel.store(true, Ordering::SeqCst);
            }
        }
        let reply = Self::waiting(&code);
        progress(reply.clone());
        tracing::info!("Twitch sign-in started from the API; waiting for the code to be approved");

        let (endpoints, keep, platforms, flows) = (
            self.endpoints.clone(),
            self.keep.clone(),
            self.platforms.clone(),
            self.flows.clone(),
        );
        std::thread::Builder::new()
            .name("twitch-sign-in".into())
            .spawn(move || {
                let end = twitch::poll_login(&endpoints, &client_id, &code, &cancel);
                // Only the newest sign-in may clear the slot.
                {
                    let mut f = flows.lock().unwrap();
                    if f.get("twitch").is_some_and(|f| f.id == id) {
                        f.remove("twitch");
                    }
                }
                let event = |state: &str, message: String| {
                    json!({ "platform": "twitch", "state": state, "message": message })
                };
                match end {
                    Ok(creds) => match keep(&creds) {
                        Ok(()) => {
                            platforms.twitch_signed_in();
                            let account = platforms
                                .check_twitch_events()
                                .and(platforms.twitch_status()["account"].as_str().map(String::from));
                            tracing::info!("Twitch signed in from the API");
                            let mut e = event(
                                "signed_in",
                                match &account {
                                    Some(a) => format!("signed in to Twitch as {a}"),
                                    None => "signed in to Twitch".into(),
                                },
                            );
                            e["account"] = json!(account);
                            progress(e);
                        }
                        Err(why) => {
                            tracing::warn!("Twitch sign-in not kept: {why}");
                            progress(event("error", format!("couldn't keep the sign-in: {why}")));
                        }
                    },
                    Err(twitch::LoginEnd::Expired) => {
                        progress(event("expired", twitch::LoginEnd::Expired.to_string()))
                    }
                    Err(twitch::LoginEnd::Denied) => {
                        progress(event("denied", twitch::LoginEnd::Denied.to_string()))
                    }
                    Err(twitch::LoginEnd::Cancelled) => {
                        progress(event("cancelled", twitch::LoginEnd::Cancelled.to_string()))
                    }
                    Err(twitch::LoginEnd::Failed(why)) => {
                        tracing::warn!("Twitch sign-in failed: {why}");
                        progress(event("error", why));
                    }
                }
            })
            .map_err(|e| AccountError::Platform(format!("couldn't start the sign-in: {e}")))?;
        Ok(reply)
    }

    /// The waiting sign-in for `platform`, for `status`: what `sign_in` answered, or `None`.
    pub fn waiting_json(&self, platform: &str) -> Option<Value> {
        self.flows
            .lock()
            .unwrap()
            .get(platform)
            .map(|f| Self::waiting(&f.code))
    }
}

fn platform(p: &str) -> Result<&'static str, AccountError> {
    match p {
        "twitch" => Ok("twitch"),
        "youtube" => Err(AccountError::Refused(
            "YouTube can't be signed in from the API yet: run `castwright-engine youtube-login` on the engine's machine".into(),
        )),
        other => Err(AccountError::Refused(format!(
            "no platform `{other}` to sign in to (there's twitch)"
        ))),
    }
}

impl castwright_api::accounts::Accounts for Accounts {
    fn sign_in(&self, p: &str, progress: Progress) -> Result<Value, AccountError> {
        if self.off {
            return Err(AccountError::Refused(format!(
                "{}: sign-in isn't available. Start it without that to sign in",
                crate::secrets::PLATFORMS_OFF
            )));
        }
        match platform(p)? {
            "twitch" => self.twitch_sign_in(progress),
            _ => unreachable!(),
        }
    }

    fn cancel(&self, p: &str) -> Result<Value, AccountError> {
        let p = platform(p)?;
        let flow = self.flows.lock().unwrap().remove(p);
        if let Some(f) = &flow {
            f.cancel.store(true, Ordering::SeqCst);
        }
        Ok(json!({ "platform": p, "cancelled": flow.is_some() }))
    }
}

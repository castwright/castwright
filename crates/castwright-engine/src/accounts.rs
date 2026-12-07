// SPDX-License-Identifier: AGPL-3.0-or-later
//! Platform sign-in started from the API (castwright/castwright#270, #272): the engine side of
//! [`castwright_api::accounts`].
//!
//! Both platforms run a device-code flow: the engine asks for a code, hands the desk what to
//! show, polls on a thread of its own and stores the refresh token in the keyring. Then
//! [`Platforms`] drops the old session and tells whoever reads that platform, so stream info,
//! EventSub, the chat and the counts all move to the new sign-in without a restart. No token
//! reaches a reply, an event or the log.
//!
//! - **Twitch:** the same flow as `castwright-engine twitch-login` ([`twitch`]). The client ID
//!   comes from the config's `[twitch] client_id`, else from the stored sign-in; never from
//!   the caller.
//! - **YouTube:** Google's flow for "TVs and Limited Input devices" ([`youtube::start_device_login`]).
//!   It needs its own OAuth client of that type, found by [`youtube::device_client`]: the
//!   config's `[youtube] device_client_id` + `device_client_secret_ref`, else the keyring's
//!   `castwright/youtube-device-client`. Without one, the call answers 400 and says what to
//!   set up. `castwright-engine youtube-login` (the loopback flow) works as before.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_api::accounts::{AccountError, Progress};
use serde_json::{Value, json};

use crate::stream_info::Platforms;
use crate::twitch::{self, LoginEnd};
use crate::youtube;

/// Where the client ID comes from: the config, else the stored sign-in.
pub type ClientId = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Keeps a new sign-in: the keyring in the engine, a test's own store in tests.
pub type Keep = Arc<dyn Fn(&twitch::Credentials) -> Result<(), String> + Send + Sync>;

/// The limited-input client, looked up on each sign-in. The error says what to set up.
pub type YouTubeClient = Arc<dyn Fn() -> Result<youtube::Client, String> + Send + Sync>;
/// Keeps a new YouTube sign-in.
pub type YouTubeKeep = Arc<dyn Fn(&youtube::Credentials) -> Result<(), String> + Send + Sync>;

/// How YouTube sign-ins run: where Google answers, the limited-input client, and where a new
/// sign-in is kept.
#[derive(Clone)]
pub struct YouTubeSetup {
    pub endpoints: youtube::Endpoints,
    pub client: YouTubeClient,
    pub keep: YouTubeKeep,
}

impl YouTubeSetup {
    /// No limited-input client: a sign-in answers 400 with what to set up.
    fn none() -> Self {
        Self {
            endpoints: youtube::Endpoints::default(),
            client: Arc::new(|| Err(youtube::NO_DEVICE_CLIENT.into())),
            keep: Arc::new(|_| Err("no YouTube store".into())),
        }
    }
}

/// What a waiting sign-in shows.
#[derive(Clone)]
struct Shown {
    user_code: String,
    verification_uri: String,
    expires: Instant,
}

impl Shown {
    fn expires_in(&self) -> Duration {
        self.expires.saturating_duration_since(Instant::now())
    }
}

/// One waiting sign-in.
struct Flow {
    id: u64,
    cancel: Arc<AtomicBool>,
    shown: Shown,
}

type Flows = Arc<Mutex<HashMap<&'static str, Flow>>>;

pub struct Accounts {
    platforms: Arc<Platforms>,
    endpoints: twitch::Endpoints,
    client_id: ClientId,
    keep: Keep,
    youtube: YouTubeSetup,
    flows: Flows,
    next: Mutex<u64>,
    /// `CASTWRIGHT_PLATFORMS=off` (#276): every sign-in is refused.
    off: bool,
}

impl Accounts {
    /// The engine's: Twitch and Google themselves, the keyring. `extra` is the config's
    /// tables (`[twitch]`, `[youtube]`).
    pub fn new(platforms: Arc<Platforms>, extra: &toml::Table) -> Self {
        let config_client_id = Self::config_client_id(extra);
        let yt_extra = extra.clone();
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
        .with_youtube(YouTubeSetup {
            endpoints: youtube::Endpoints::default(),
            client: Arc::new(move || youtube::device_client(&yt_extra)),
            keep: Arc::new(|c| {
                crate::secrets::store_sign_in(
                    youtube::KEYRING_ACCOUNT,
                    &serde_json::to_string(c).map_err(|e| e.to_string())?,
                )
            }),
        })
    }

    /// Against `endpoints`, keeping Twitch sign-ins with `keep`. YouTube has no client until
    /// [`Self::with_youtube`]. Tests use this.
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
            youtube: YouTubeSetup::none(),
            flows: Arc::default(),
            next: Mutex::new(0),
            off: false,
        }
    }

    /// Sign in to YouTube with `setup`.
    pub fn with_youtube(mut self, setup: YouTubeSetup) -> Self {
        self.youtube = setup;
        self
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

    fn waiting(platform: &str, shown: &Shown) -> Value {
        json!({
            "platform": platform,
            "state": "waiting",
            "user_code": shown.user_code,
            "verification_uri": shown.verification_uri,
            "expires_in": shown.expires_in().as_secs(),
            "message": format!("open {} and enter {}", shown.verification_uri, shown.user_code),
        })
    }

    /// The code a sign-in for `platform` already waits on, if it hasn't run out.
    fn already_waiting(&self, platform: &'static str) -> Option<Value> {
        let flows = self.flows.lock().unwrap();
        let f = flows.get(platform)?;
        (f.shown.expires_in().as_secs() > 0).then(|| Self::waiting(platform, &f.shown))
    }

    /// Record a new waiting sign-in for `platform` (cancelling an older one), tell every desk,
    /// and run `finish` on a thread of its own: it polls, keeps the sign-in and returns the
    /// account's name.
    fn start(
        &self,
        platform: &'static str,
        name: &'static str,
        shown: Shown,
        progress: Progress,
        finish: impl FnOnce(&AtomicBool) -> Result<Option<String>, LoginEnd> + Send + 'static,
    ) -> Result<Value, AccountError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let id = {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            *n
        };
        if let Some(old) = self.flows.lock().unwrap().insert(
            platform,
            Flow {
                id,
                cancel: cancel.clone(),
                shown: shown.clone(),
            },
        ) {
            old.cancel.store(true, Ordering::SeqCst);
        }
        let reply = Self::waiting(platform, &shown);
        progress(reply.clone());
        tracing::info!("{name} sign-in started from the API; waiting for the code to be approved");

        let flows = self.flows.clone();
        std::thread::Builder::new()
            .name(format!("{platform}-sign-in"))
            .spawn(move || {
                let end = finish(&cancel);
                // Only the newest sign-in may clear the slot.
                {
                    let mut f = flows.lock().unwrap();
                    if f.get(platform).is_some_and(|f| f.id == id) {
                        f.remove(platform);
                    }
                }
                let event = |state: &str, message: String| {
                    json!({ "platform": platform, "state": state, "message": message })
                };
                match end {
                    Ok(account) => {
                        tracing::info!("{name} signed in from the API");
                        let mut e = event(
                            "signed_in",
                            match &account {
                                Some(a) => format!("signed in to {name} as {a}"),
                                None => format!("signed in to {name}"),
                            },
                        );
                        e["account"] = json!(account);
                        progress(e);
                    }
                    Err(LoginEnd::Expired) => progress(event("expired", LoginEnd::Expired.to_string())),
                    Err(LoginEnd::Denied) => progress(event(
                        "denied",
                        match platform {
                            "youtube" => "the sign-in was declined on Google".into(),
                            _ => LoginEnd::Denied.to_string(),
                        },
                    )),
                    Err(LoginEnd::Cancelled) => {
                        progress(event("cancelled", LoginEnd::Cancelled.to_string()))
                    }
                    Err(LoginEnd::Failed(why)) => {
                        tracing::warn!("{name} sign-in failed: {why}");
                        progress(event("error", why));
                    }
                }
            })
            .map_err(|e| AccountError::Platform(format!("couldn't start the sign-in: {e}")))?;
        Ok(reply)
    }

    fn twitch_sign_in(&self, progress: Progress) -> Result<Value, AccountError> {
        if let Some(v) = self.already_waiting("twitch") {
            // Already waiting: every desk shows the same code.
            return Ok(v);
        }
        let client_id = (self.client_id)().ok_or_else(|| {
            AccountError::Refused(
                "no Twitch client ID: add `[twitch] client_id = \"…\"` to the config, or run `castwright-engine twitch-login <client-id>` once".into(),
            )
        })?;
        let code =
            twitch::start_login(&self.endpoints, &client_id).map_err(AccountError::Platform)?;
        let shown = Shown {
            user_code: code.user_code.clone(),
            verification_uri: code.verification_uri.clone(),
            expires: Instant::now() + code.expires_in(),
        };
        let (endpoints, keep, platforms) = (
            self.endpoints.clone(),
            self.keep.clone(),
            self.platforms.clone(),
        );
        self.start("twitch", "Twitch", shown, progress, move |cancel| {
            let creds = twitch::poll_login(&endpoints, &client_id, &code, cancel)?;
            keep(&creds).map_err(|why| {
                tracing::warn!("Twitch sign-in not kept: {why}");
                LoginEnd::Failed(format!("couldn't keep the sign-in: {why}"))
            })?;
            platforms.twitch_signed_in();
            Ok(platforms.check_twitch_events().and(
                platforms.twitch_status()["account"]
                    .as_str()
                    .map(String::from),
            ))
        })
    }

    fn youtube_sign_in(&self, progress: Progress) -> Result<Value, AccountError> {
        if let Some(v) = self.already_waiting("youtube") {
            return Ok(v);
        }
        let client = (self.youtube.client)().map_err(AccountError::Refused)?;
        let code =
            youtube::start_device_login(&self.youtube.endpoints, &client).map_err(|e| match e {
                youtube::DeviceStartError::Client(m) => AccountError::Refused(m),
                youtube::DeviceStartError::Other(m) => AccountError::Platform(m),
            })?;
        let shown = Shown {
            user_code: code.user_code.clone(),
            verification_uri: code.verification_uri.clone(),
            expires: Instant::now() + code.expires_in(),
        };
        let (endpoints, keep, platforms) = (
            self.youtube.endpoints.clone(),
            self.youtube.keep.clone(),
            self.platforms.clone(),
        );
        self.start("youtube", "YouTube", shown, progress, move |cancel| {
            let creds = youtube::poll_device_login(&endpoints, &client, &code, cancel)?;
            keep(&creds).map_err(|why| {
                tracing::warn!("YouTube sign-in not kept: {why}");
                LoginEnd::Failed(format!("couldn't keep the sign-in: {why}"))
            })?;
            platforms.youtube_signed_in();
            Ok(platforms.check_youtube())
        })
    }

    /// The waiting sign-in for `platform`, for `status`: what `sign_in` answered, or `None`.
    pub fn waiting_json(&self, platform: &str) -> Option<Value> {
        self.flows
            .lock()
            .unwrap()
            .get(platform)
            .map(|f| Self::waiting(platform, &f.shown))
    }
}

fn platform(p: &str) -> Result<&'static str, AccountError> {
    match p {
        "twitch" => Ok("twitch"),
        "youtube" => Ok("youtube"),
        other => Err(AccountError::Refused(format!(
            "no platform `{other}` to sign in to (there's twitch and youtube)"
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
            _ => self.youtube_sign_in(progress),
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

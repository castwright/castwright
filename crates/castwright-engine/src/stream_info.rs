// SPDX-License-Identifier: AGPL-3.0-or-later
//! The stream's title, category and tags on the platforms (§2.21, castwright/castwright#88), for
//! the API's `/stream-info`: Twitch's channel info through [`crate::twitch`], and on YouTube the
//! broadcast the next go-live uses, through [`crate::youtube`]. A `[[preset]]` from the config
//! fills in a change, with `{{key}}`s taken from the data channel's on-air keys only.

use castwright_core::markers::TwitchResult;
use castwright_core::polls::{Missing, Mode, Opened, PollSpec};
use std::sync::{Arc, Mutex};

use castwright_core::data::DataStore;
use castwright_core::presets::Preset;

use serde_json::{Value, json};

use crate::youtube_session::{self, KeyError, Session};
use crate::{twitch, youtube};

/// The platforms, each signed in once and kept: signing in refreshes a token (Twitch's
/// rotates), so it's done again only when a platform stops taking the session. YouTube's is
/// also done again whenever the stored sign-in changes, and while live everything YouTube
/// goes through the go-live's own session (#555).
#[derive(Default)]
pub struct Platforms {
    twitch: Mutex<Option<twitch::Api>>,
    /// The YouTube session off air, with the identity of the stored sign-in it was made from
    /// ([`youtube::Credentials::identity`]): a different one stored means sign in again.
    youtube: Mutex<Option<(u64, Arc<Session>)>>,
    /// The go-live's YouTube session and broadcast, while live (#555).
    youtube_live: Mutex<Option<youtube_session::Live>>,
    /// The last YouTube preflight: when, for which sign-in and keys, and what it found. Kept
    /// [`PREFLIGHT_FOR`] so a desk asking often doesn't spend quota on every look.
    youtube_preflight: Mutex<
        Option<(
            std::time::Instant,
            u64,
            Vec<castwright_core::preflight::Problem>,
        )>,
    >,
    /// The `[output.youtube]` destination whose broadcast is shown: its id and key reference.
    /// Follows the rig profile ([`Self::set_youtube_output`]).
    youtube_output: Mutex<Option<(String, String)>>,
    presets: Vec<Preset>,
    /// Where presets' `{{key}}`s come from.
    data: Option<Arc<DataStore>>,
    /// A YouTube change made while no broadcast was waiting: going live applies it to the
    /// broadcast it finds or creates.
    youtube_pending: PendingYouTube,
    /// Whether a Twitch sign-in is stored, as last looked (`None` before the first look), so
    /// `status` can say without asking the keyring every second.
    twitch_stored: Mutex<Option<bool>>,
    /// Bumps on each new Twitch sign-in, so EventSub and the counts pick it up at once.
    sign_ins: tokio::sync::watch::Sender<u64>,
    /// How to sign in to Twitch and whether a sign-in is stored. `None`: the keyring and
    /// Twitch itself. Tests point it elsewhere ([`Self::with_twitch`]).
    twitch_source: Option<TwitchSource>,
    /// Whether a YouTube sign-in is stored, as last looked (`None` before the first look).
    youtube_stored: Mutex<Option<bool>>,
    /// The signed-in YouTube channel (id, title) and granted scopes, once connected.
    youtube_account: Mutex<Option<YouTubeAccount>>,
    /// Bumps on each new YouTube sign-in (#272), so the chat and counts readers pick it up.
    youtube_sign_ins: tokio::sync::watch::Sender<u64>,
    /// How to sign in to YouTube. `None`: the keyring and Google. Tests point it elsewhere.
    youtube_source: Option<YouTubeSource>,
    /// `CASTWRIGHT_PLATFORMS=off` (#276): no sign-in, no call to Twitch or YouTube.
    off: bool,
}

/// Who YouTube says is signed in.
#[derive(Debug, Clone)]
struct YouTubeAccount {
    channel_id: String,
    title: String,
    scopes: Vec<String>,
}

/// Signs in to YouTube, says whether there's a sign-in stored, and which one it is.
#[derive(Clone)]
pub struct YouTubeSource {
    pub connect: Arc<dyn Fn() -> Result<youtube::Api, String> + Send + Sync>,
    pub stored: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The stored sign-in's identity ([`youtube::Credentials::identity`]), `None` when none is
    /// stored. A change means sign in again.
    pub identity: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
}

/// How long a YouTube preflight answer is reused for the same sign-in and keys.
pub const PREFLIGHT_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// Each destination whose stream key resolves, with the key.
fn resolved(
    destinations: &[(String, String, castwright_core::model::YouTubeLatency)],
) -> Vec<(&String, &String, String)> {
    destinations
        .iter()
        .filter_map(|(o, r, _)| Some((o, r, crate::secrets::resolve(r).ok()?)))
        .collect()
}

/// Signs in to Twitch, and says whether there's a sign-in stored.
#[derive(Clone)]
pub struct TwitchSource {
    pub connect: Arc<dyn Fn() -> Result<twitch::Api, String> + Send + Sync>,
    pub stored: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// A YouTube change kept for the next go-live's broadcast, shared with whatever goes live.
pub type PendingYouTube = Arc<Mutex<Option<youtube::InfoUpdate>>>;

/// `https://www.googleapis.com/auth/youtube.readonly` → `youtube.readonly`.
fn short_scope(s: &str) -> &str {
    s.strip_prefix("https://www.googleapis.com/auth/")
        .unwrap_or(s)
}

/// A session the platform no longer takes: sign in again and retry once.
pub(crate) fn expired(e: &str) -> bool {
    e.contains("401")
        || e.contains("nvalid OAuth token")
        || e.contains("Invalid Credentials")
        || e.contains("invalid authentication credentials")
        || e.contains("authError")
}

/// Run `f` on the session in `slot`, signing in with `connect` first if there's none and once
/// more if the session was refused.
fn with<A, T>(
    slot: &Mutex<Option<A>>,
    connect: impl Fn() -> Result<A, String>,
    f: impl Fn(&A) -> Result<T, String>,
) -> Result<T, String> {
    let mut slot = slot.lock().unwrap();
    if let Some(api) = slot.as_ref() {
        match f(api) {
            Ok(v) => return Ok(v),
            Err(e) if !expired(&e) => return Err(e),
            Err(_) => *slot = None,
        }
    }
    let api = connect()?;
    let r = f(&api);
    *slot = Some(api);
    r
}

impl Platforms {
    /// `youtube_output`: the `[output.youtube]` destination (id, stream key reference) whose
    /// broadcast to show and change, if the config has one.
    pub fn new(youtube_output: Option<(String, String)>) -> Self {
        Self {
            youtube_output: Mutex::new(youtube_output),
            ..Default::default()
        }
    }

    /// Show another destination's broadcast: the new rig profile's, after a switch.
    pub fn set_youtube_output(&self, output: Option<(String, String)>) {
        *self.youtube_output.lock().unwrap() = output;
    }

    fn youtube_output(&self) -> Option<(String, String)> {
        self.youtube_output.lock().unwrap().clone()
    }

    /// Leave Twitch and YouTube out: every call says they're off, and nothing signs in.
    pub fn with_platforms_off(mut self, off: bool) -> Self {
        self.off = off;
        self
    }

    /// Whether Twitch and YouTube are off ([`Self::with_platforms_off`]).
    pub fn off(&self) -> bool {
        self.off
    }

    /// Sign in to Twitch through `source` instead of the keyring.
    pub fn with_twitch(mut self, source: TwitchSource) -> Self {
        self.twitch_source = Some(source);
        self
    }

    /// Sign in to YouTube through `source` instead of the keyring.
    pub fn with_youtube(mut self, source: YouTubeSource) -> Self {
        self.youtube_source = Some(source);
        self
    }

    /// How to sign in to YouTube with what's stored now.
    pub fn youtube_sign_in(&self) -> youtube_session::SignIn {
        if self.off {
            return Arc::new(|| Err(crate::secrets::PLATFORMS_OFF.into()));
        }
        match &self.youtube_source {
            Some(s) => s.connect.clone(),
            None => youtube_session::keyring(),
        }
    }

    /// Which YouTube sign-in is stored now; `None` when there isn't one.
    fn youtube_identity(&self) -> Option<u64> {
        match &self.youtube_source {
            Some(s) => (s.identity)(),
            None => youtube::stored_credentials().ok().map(|c| c.identity()),
        }
    }

    /// The YouTube session to use now: the go-live's while live; off air, the stored
    /// sign-in's, signed in again whenever the stored one changes (#555).
    pub fn youtube_session(&self) -> Result<Arc<Session>, String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        if let Some(l) = self.youtube_live.lock().unwrap().as_ref() {
            return Ok(l.session.clone());
        }
        let id = self.youtube_identity();
        let mut slot = self.youtube.lock().unwrap();
        if let (Some((had, s)), Some(id)) = (slot.as_ref(), id)
            && *had == id
        {
            return Ok(s.clone());
        }
        let s = Session::open(self.youtube_sign_in())?;
        self.set_youtube_account(&s);
        *slot = id.map(|id| (id, s.clone()));
        Ok(s)
    }

    /// `f` on the YouTube session; off air, once more on a fresh sign-in if YouTube refused
    /// the session.
    fn on_youtube<T>(&self, f: impl Fn(&Session) -> Result<T, String>) -> Result<T, String> {
        let s = self.youtube_session()?;
        match f(&s) {
            Err(e) if expired(&e) && self.youtube_live.lock().unwrap().is_none() => {
                *self.youtube.lock().unwrap() = None;
                f(&*self.youtube_session()?)
            }
            r => r,
        }
    }

    fn set_youtube_account(&self, s: &Session) {
        *self.youtube_account.lock().unwrap() = Some(YouTubeAccount {
            channel_id: s.channel().id.clone(),
            title: s.channel().title.clone(),
            scopes: s.api().scopes().to_vec(),
        });
    }

    /// Going live on YouTube (`Some`) or off air (`None`, #555). While live, stream info,
    /// polls and `status` use the go-live's session and broadcast, and nothing else signs in.
    pub fn set_youtube_live(&self, live: Option<youtube_session::Live>) {
        if let Some(l) = &live {
            self.set_youtube_account(&l.session);
        }
        *self.youtube_live.lock().unwrap() = live;
    }

    /// The go-live's YouTube session and broadcast, while live.
    pub fn youtube_live(&self) -> Option<youtube_session::Live> {
        self.youtube_live.lock().unwrap().clone()
    }

    /// Preflight for going live on YouTube (#555), off air, for each `[output.youtube]`
    /// destination as (output id, key reference, configured latency):
    /// - **fatal** when the signed-in channel doesn't own the destination's stream key;
    /// - a warning when the broadcast going live would reuse is Unlisted or Private, or isn't at
    ///   the configured latency;
    /// - a warning when YouTube can't be checked at all (no sign-in, no network).
    ///
    /// A missing key is left to the core checks. The answer is reused for [`PREFLIGHT_FOR`]
    /// while the sign-in and keys stay the same.
    pub fn youtube_preflight(
        &self,
        destinations: &[(String, String, castwright_core::model::YouTubeLatency)],
    ) -> Vec<castwright_core::preflight::Problem> {
        use castwright_core::preflight::{Area, Problem, Severity};
        if self.off || destinations.is_empty() {
            return Vec::new();
        }
        let keys = resolved(destinations);
        let memo = self.preflight_memo(destinations, &keys);
        if let Some(p) = self.fresh_preflight(memo) {
            return p;
        }
        let problem = |severity, subject: &str, message: String| Problem {
            severity,
            area: Area::Platform,
            subject: subject.to_string(),
            message,
        };
        let mut out = Vec::new();
        match self.youtube_session() {
            Err(e) => {
                for (o, _, _) in &keys {
                    out.push(problem(
                        Severity::Warning,
                        o,
                        format!("couldn't check YouTube before going live: {e}. The video still goes out, but the broadcast may not start and chat won't be read"),
                    ));
                }
            }
            Ok(s) => {
                for (o, key_ref, key) in &keys {
                    let latency = destinations
                        .iter()
                        .find(|(d, _, _)| d == *o)
                        .map(|(_, _, l)| *l)
                        .unwrap_or_default();
                    match s.inspect(key, key_ref) {
                        Ok(Some(b)) => out.extend(
                            b.reuse_warnings(latency)
                                .into_iter()
                                .map(|w| problem(Severity::Warning, o, w)),
                        ),
                        Ok(None) => {}
                        Err(KeyError::Mismatch(m)) => out.push(problem(Severity::Fatal, o, m)),
                        Err(KeyError::Other(e)) => out.push(problem(
                            Severity::Warning,
                            o,
                            format!("couldn't check YouTube before going live: {e}"),
                        )),
                    }
                }
            }
        }
        *self.youtube_preflight.lock().unwrap() =
            Some((std::time::Instant::now(), memo, out.clone()));
        out
    }

    /// What [`Self::youtube_preflight`] last said, while it's fresh and for the same sign-in
    /// and keys; nothing otherwise. Never calls YouTube, so it's safe to ask again and again.
    pub fn youtube_preflight_known(
        &self,
        destinations: &[(String, String, castwright_core::model::YouTubeLatency)],
    ) -> Vec<castwright_core::preflight::Problem> {
        if self.off || destinations.is_empty() {
            return Vec::new();
        }
        let memo = self.preflight_memo(destinations, &resolved(destinations));
        self.fresh_preflight(memo).unwrap_or_default()
    }

    fn fresh_preflight(&self, memo: u64) -> Option<Vec<castwright_core::preflight::Problem>> {
        let last = self.youtube_preflight.lock().unwrap();
        let (at, m, p) = last.as_ref()?;
        (*m == memo && at.elapsed() < PREFLIGHT_FOR).then(|| p.clone())
    }

    /// The sign-in, keys and latencies an answer is for.
    fn preflight_memo(
        &self,
        destinations: &[(String, String, castwright_core::model::YouTubeLatency)],
        keys: &[(&String, &String, String)],
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.youtube_identity().hash(&mut h);
        for (o, r, k) in keys {
            (o, r, k).hash(&mut h);
        }
        destinations
            .iter()
            .map(|(_, _, l)| l.api_value())
            .collect::<Vec<_>>()
            .hash(&mut h);
        h.finish()
    }

    fn youtube_stored(&self) -> bool {
        if self.off {
            return false;
        }
        match &self.youtube_source {
            Some(s) => (s.stored)(),
            None => youtube::stored(),
        }
    }

    /// `status.platforms.youtube` (#272): whether signed in (`null` before the first look),
    /// the channel (`account` is its title, `channel` its id) and the granted scopes, short
    /// (`youtube`, `youtube.readonly`). Never touches the network or the keyring.
    /// With platforms off: `{"disabled": true, "signed_in": false, …, "message"}`.
    pub fn youtube_status(&self) -> Value {
        if self.off {
            return json!({
                "disabled": true,
                "signed_in": false,
                "account": null,
                "channel": null,
                "scopes": [],
                "message": crate::secrets::PLATFORMS_OFF,
            });
        }
        match self.youtube_account.lock().unwrap().as_ref() {
            Some(a) => json!({
                "signed_in": true,
                "account": a.title,
                "channel": a.channel_id,
                "scopes": a.scopes.iter().map(|s| short_scope(s)).collect::<Vec<_>>(),
            }),
            None => json!({
                "signed_in": *self.youtube_stored.lock().unwrap(),
                "account": null,
                "channel": null,
                "scopes": [],
            }),
        }
    }

    /// Note whether a YouTube sign-in is stored, for [`Self::youtube_status`]. Asks the keyring
    /// only, never YouTube.
    pub fn check_youtube_stored(&self) -> bool {
        let stored = self.youtube_stored();
        *self.youtube_stored.lock().unwrap() = Some(stored);
        stored
    }

    /// Look up the YouTube sign-in, if one is stored: who it is and what it was granted, for
    /// [`Self::youtube_status`]. Blocks; one quota unit. `None` when not signed in or YouTube
    /// can't be reached. The answer is the channel's title.
    pub fn check_youtube(&self) -> Option<String> {
        if !self.check_youtube_stored() {
            *self.youtube_account.lock().unwrap() = None;
            return None;
        }
        // While live that's the go-live's channel; off air, whoever is stored now (#555).
        match self.youtube_session() {
            Ok(s) => {
                self.set_youtube_account(&s);
                Some(s.channel().title.clone())
            }
            Err(e) => {
                tracing::warn!("YouTube sign-in: {e}");
                None
            }
        }
    }

    /// A new YouTube sign-in was stored: the next call signs in with it, and the chat and
    /// counts readers are told.
    pub fn youtube_signed_in(&self) {
        *self.youtube.lock().unwrap() = None;
        *self.youtube_account.lock().unwrap() = None;
        *self.youtube_stored.lock().unwrap() = Some(true);
        self.youtube_sign_ins.send_modify(|n| *n += 1);
    }

    /// Bumps each time [`Self::youtube_signed_in`] runs.
    pub fn youtube_sign_ins(&self) -> tokio::sync::watch::Receiver<u64> {
        self.youtube_sign_ins.subscribe()
    }

    fn twitch_stored(&self) -> bool {
        if self.off {
            return false;
        }
        match &self.twitch_source {
            Some(s) => (s.stored)(),
            None => twitch::stored_client_id().is_some(),
        }
    }

    /// Keep YouTube changes made before there's a broadcast in `pending`, for going live.
    pub fn with_youtube_pending(mut self, pending: PendingYouTube) -> Self {
        self.youtube_pending = pending;
        self
    }

    /// The config's presets, filled from `data`'s on-air keys when applied.
    pub fn with_presets(mut self, presets: Vec<Preset>, data: Option<Arc<DataStore>>) -> Self {
        self.presets = presets;
        self.data = data;
        self
    }

    /// The platforms a preset goes to: Twitch once signed in, YouTube with a destination.
    fn preset_platforms(&self) -> Vec<&'static str> {
        let mut p = Vec::new();
        if self.off {
            return p;
        }
        if crate::twitch::stored_client_id().is_some() {
            p.push("twitch");
        }
        if self.youtube_output().is_some() {
            p.push("youtube");
        }
        p
    }

    /// Preset `id`'s change, filled from the data channel's on-air keys.
    fn preset_change(&self, id: &str, platforms: &[&str]) -> Result<Value, String> {
        let p = self
            .presets
            .iter()
            .find(|p| p.id.as_str() == id)
            .ok_or_else(|| {
                let ids: Vec<_> = self.presets.iter().map(|p| p.id.as_str()).collect();
                if ids.is_empty() {
                    format!("no preset `{id}`: the config has no [[preset]]")
                } else {
                    format!("no preset `{id}` (there's {})", ids.join(", "))
                }
            })?;
        Ok(p.change(platforms, |k| self.data.as_ref()?.on_air(k)))
    }

    /// Each preset for the control page: id, name, and the keys it uses that won't be filled
    /// because they aren't allowed on air.
    fn presets_json(&self) -> Value {
        self.presets
            .iter()
            .map(|p| {
                let off_air: Vec<String> = p
                    .keys()
                    .into_iter()
                    .filter(|k| !self.data.as_ref().is_some_and(|d| d.whitelist().allows(k)))
                    .collect();
                json!({ "id": p.id, "name": p.label(), "off_air": off_air })
            })
            .collect()
    }

    fn twitch<T>(&self, f: impl Fn(&twitch::Api) -> Result<T, String>) -> Result<T, String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        match &self.twitch_source {
            Some(s) => with(&self.twitch, || (s.connect)(), f),
            None => with(&self.twitch, twitch::Api::connect, f),
        }
    }

    /// Whether the Twitch sign-in can read stream events, as last checked: `None` when not
    /// signed in or not connected yet. Never touches the network, so `status` can ask.
    pub fn twitch_events(&self) -> Option<twitch::EventAccess> {
        self.twitch
            .lock()
            .unwrap()
            .as_ref()
            .map(|api| api.event_access().clone())
    }

    /// `status.platforms.twitch` (#270): whether signed in (`null` before the first look),
    /// the account name and granted scopes once connected, and what events can read. Never
    /// touches the network or the keyring.
    pub fn twitch_status(&self) -> Value {
        if self.off {
            return json!({
                "disabled": true,
                "signed_in": false,
                "account": null,
                "scopes": [],
                "message": crate::secrets::PLATFORMS_OFF,
            });
        }
        let slot = self.twitch.lock().unwrap();
        let Some(api) = slot.as_ref() else {
            return json!({
                "signed_in": *self.twitch_stored.lock().unwrap(),
                "account": null,
                "scopes": [],
            });
        };
        let mut v = api.event_access().to_json();
        // Polls (#443): whether this sign-in can run them, and whether they're Twitch's own
        // or chat votes.
        v["polls"] = json!(if api.poll_access().is_ok() {
            "ready"
        } else {
            "sign_in_again"
        });
        v["native_polls"] = json!(api.native_polls());
        // Ad breaks (#870).
        v["ads"] = json!(if api.ad_access().is_ok() {
            "ready"
        } else {
            "sign_in_again"
        });
        // Stream markers (#687).
        v["markers"] = json!(if api.marker_access().is_ok() {
            "ready"
        } else {
            "sign_in_again"
        });
        v["signed_in"] = json!(true);
        v["account"] = json!(api.account());
        v["scopes"] = json!(api.scopes());
        v
    }

    /// A new Twitch sign-in was stored: the next call signs in with it, and EventSub and the
    /// counts are told.
    pub fn twitch_signed_in(&self) {
        *self.twitch.lock().unwrap() = None;
        *self.twitch_stored.lock().unwrap() = Some(true);
        self.sign_ins.send_modify(|n| *n += 1);
    }

    /// Bumps each time [`Self::twitch_signed_in`] runs.
    pub fn sign_ins(&self) -> tokio::sync::watch::Receiver<u64> {
        self.sign_ins.subscribe()
    }

    /// Connect to Twitch if signed in and not connected yet, so [`Self::twitch_events`] has
    /// an answer. Blocks. `None` when not signed in or Twitch can't be reached (stream info
    /// says why).
    pub fn check_twitch_events(&self) -> Option<twitch::EventAccess> {
        let stored = self.twitch_stored();
        *self.twitch_stored.lock().unwrap() = Some(stored);
        if !stored {
            return None;
        }
        self.twitch(|api| Ok(api.event_access().clone())).ok()
    }

    /// Whether the Twitch sign-in can make stream markers (#687), for preflight: `None` when
    /// not signed in or Twitch can't be reached. Blocks.
    pub fn check_twitch_markers(&self) -> Option<Result<(), String>> {
        if self.off || !self.twitch_stored() {
            return None;
        }
        self.twitch(|api| Ok(api.marker_access())).ok()
    }

    /// The signed-in Twitch channel's user id, for EventSub conditions. Blocks.
    pub fn twitch_broadcaster(&self) -> Result<String, String> {
        self.twitch(|api| Ok(api.broadcaster_id().to_string()))
    }

    /// Creates one EventSub subscription with the Twitch sign-in, signing in again once if the
    /// token was refused. Blocks.
    pub fn twitch_subscribe(&self, body: &Value) -> Result<(), String> {
        self.twitch(|api| api.create_subscription(body))
    }

    /// A Helix read for the counts (#218) with the Twitch sign-in. A refused token signs in
    /// again once; a missing scope doesn't (signing in again with the same scopes won't fix
    /// it). Blocks.
    pub fn twitch_helix_get(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<twitch::Reply, twitch::HelixError> {
        use twitch::HelixError;
        let r = self.twitch(|api| match api.helix_get(path, query) {
            Err(HelixError::Unauthorized(m)) if !m.to_lowercase().contains("scope") => {
                Err(format!("HTTP 401: {m}"))
            }
            other => Ok(other),
        });
        match r {
            Ok(inner) => inner,
            Err(e) if expired(&e) || e.contains("twitch-login") => Err(HelixError::Unauthorized(e)),
            Err(e) => Err(HelixError::Other(e)),
        }
    }

    /// Opens a poll on Twitch (#443): Twitch's own when the channel can run them, chat votes
    /// when it can't (no Affiliate or Partner). Blocks.
    pub fn twitch_poll_open(&self, spec: &PollSpec) -> Result<Opened, Missing> {
        if self.off {
            return Err(Missing::new("off", crate::secrets::PLATFORMS_OFF));
        }
        if !self.twitch_stored() {
            return Err(Missing::new("not_signed_in", "not signed in to Twitch"));
        }
        let chat = Opened {
            mode: Mode::Chat,
            platform_id: None,
        };
        let r = self.twitch(|api| {
            // Chat votes need no scope: only a native poll does.
            if !api.native_polls() {
                return Ok(Ok(chat.clone()));
            }
            if let Err(e) = api.poll_access() {
                return Ok(Err(Missing::new("sign_in_again", e)));
            }
            match api.create_poll(&spec.question, &spec.options, spec.duration_s) {
                Ok(id) => Ok(Ok(Opened {
                    mode: Mode::Native,
                    platform_id: Some(id),
                })),
                // "Not a partner or affiliate" (the type read at sign-in was stale): count
                // chat votes instead.
                Err(e)
                    if e.contains("HTTP 403")
                        && ["partner", "affiliate"]
                            .iter()
                            .any(|w| e.to_lowercase().contains(w)) =>
                {
                    Ok(Ok(chat.clone()))
                }
                Err(e) if e.contains("HTTP 401") && e.to_lowercase().contains("scope") => {
                    Ok(Err(Missing::new(
                        "sign_in_again",
                        format!("Twitch needs re-authorizing for polls: {e}"),
                    )))
                }
                // A refused token: sign in again and try once more.
                Err(e) if expired(&e) => Err(e),
                Err(e) => Ok(Err(Missing::new("failed", e))),
            }
        });
        r.unwrap_or_else(|e| Err(Missing::new("failed", e)))
    }

    /// A Twitch stream marker at this moment (#687), with `note` as its description. Never an
    /// error: what Twitch said, or why it wasn't asked, is the answer. Blocks.
    pub fn twitch_marker(&self, note: Option<&str>) -> TwitchResult {
        use castwright_core::markers::TwitchState;
        if self.off {
            return TwitchResult::not(TwitchState::Off, crate::secrets::PLATFORMS_OFF);
        }
        if !self.twitch_stored() {
            return TwitchResult::not(TwitchState::NotSignedIn, "not signed in to Twitch");
        }
        let r = self.twitch(|api| {
            if let Err(e) = api.marker_access() {
                return Ok(TwitchResult::not(TwitchState::MissingScope, e));
            }
            match api.create_marker(note) {
                Ok((id, position)) => Ok(TwitchResult::created(id, position)),
                Err(e) if e.contains("HTTP 401") && e.to_lowercase().contains("scope") => {
                    Ok(TwitchResult::not(
                        TwitchState::MissingScope,
                        format!("Twitch stream markers need re-authorizing: {e}"),
                    ))
                }
                // Not live, or the channel keeps no VODs.
                Err(e) if e.contains("HTTP 404") => Ok(TwitchResult::not(
                    TwitchState::NotLive,
                    format!("Twitch has no live stream to mark (or VODs are off): {e}"),
                )),
                // A refused token: sign in again and try once more.
                Err(e) if expired(&e) => Err(e),
                Err(e) => Ok(TwitchResult::not(TwitchState::Failed, e)),
            }
        });
        r.unwrap_or_else(|e| TwitchResult::not(TwitchState::Failed, e))
    }

    /// Whether the Twitch sign-in has the ad scopes (#870), as checked when it connected:
    /// `Ok` when it does, or when that isn't known yet. Never touches the network.
    pub fn twitch_ad_scopes(&self) -> Result<(), String> {
        self.twitch
            .lock()
            .unwrap()
            .as_ref()
            .map_or(Ok(()), |api| api.ad_access())
    }

    /// An ad call (#870) on the Twitch sign-in: a refused token signs in again and tries once
    /// more; a missing scope, Twitch saying no and anything else come back as they are.
    /// Blocks.
    fn twitch_ad<T>(
        &self,
        what: &str,
        f: impl Fn(&twitch::Api) -> Result<T, twitch::AdCallError>,
    ) -> Result<T, castwright_core::ads::AdError> {
        use castwright_core::ads::AdError;
        use twitch::AdCallError;
        if self.off {
            return Err(AdError::Failed(crate::secrets::PLATFORMS_OFF.into()));
        }
        if !self.twitch_stored() {
            return Err(AdError::Failed(format!(
                "not signed in to Twitch: no {what}"
            )));
        }
        let r = self.twitch(|api| {
            if let Err(e) = api.ad_access() {
                return Ok(Err(AdError::MissingScope(e)));
            }
            match f(api) {
                Ok(v) => Ok(Ok(v)),
                Err(e) if e.missing_scope() => Ok(Err(AdError::MissingScope(format!(
                    "{e} — sign in to Twitch again (`castwright-engine twitch-login`)"
                )))),
                // A refused token: sign in again and try once more.
                Err(AdCallError::Unauthorized(m)) => Err(format!("HTTP 401: {m}")),
                Err(AdCallError::Refused(m)) => Ok(Err(AdError::Refused(m))),
                Err(AdCallError::Other(m)) => Ok(Err(AdError::Failed(m))),
            }
        });
        r.unwrap_or_else(|e| Err(AdError::Failed(e)))
    }

    /// Get Ad Schedule (#870). Blocks.
    pub fn twitch_ad_schedule(
        &self,
    ) -> Result<castwright_core::ads::AdSchedule, castwright_core::ads::AdError> {
        self.twitch_ad("ad schedule", |api| api.ad_schedule())
    }

    /// Snooze Next Ad (#870). Blocks.
    pub fn twitch_ad_snooze(
        &self,
    ) -> Result<castwright_core::ads::Snoozed, castwright_core::ads::AdError> {
        self.twitch_ad("snooze", |api| api.snooze_ad())
    }

    /// Raids Twitch channel `login` (#878), for End stream's raid step. An error says why:
    /// not signed in, the sign-in lacks the raid scope, no such channel, or Twitch's own
    /// refusal. Blocks.
    pub fn twitch_raid(&self, login: &str) -> Result<(), String> {
        self.raid_call(|api| api.start_raid(login))
    }

    /// Calls off the raid Twitch is counting down (#898). Blocks.
    pub fn twitch_raid_cancel(&self) -> Result<(), String> {
        self.raid_call(|api| api.cancel_raid())
    }

    fn raid_call(
        &self,
        call: impl Fn(&crate::twitch::Api) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        if !self.twitch_stored() {
            return Err("not signed in to Twitch".into());
        }
        self.twitch(|api| {
            if let Err(e) = api.raid_access() {
                return Ok(Err(e));
            }
            match call(api) {
                Ok(()) => Ok(Ok(())),
                Err(e) if e.contains("HTTP 401") && e.to_lowercase().contains("scope") => {
                    Ok(Err(format!("Twitch needs re-authorizing for raids: {e}")))
                }
                // A refused token: sign in again and try once more.
                Err(e) if expired(&e) => Err(e),
                Err(e) => Ok(Err(e)),
            }
        })
        .and_then(|r| r)
    }

    /// Ends Twitch poll `id` now; its final counts when Twitch gave them. Blocks.
    pub fn twitch_poll_close(&self, id: &str) -> Result<Option<Vec<u64>>, String> {
        self.twitch(|api| api.end_poll(id))
    }

    /// Opens a poll in YouTube live chat `chat` (#443). Blocks.
    pub fn youtube_poll_open(&self, chat: &str, spec: &PollSpec) -> Result<Opened, Missing> {
        if self.off {
            return Err(Missing::new("off", crate::secrets::PLATFORMS_OFF));
        }
        if !self.youtube_stored() {
            return Err(Missing::new("not_signed_in", "not signed in to YouTube"));
        }
        self.on_youtube(|s| s.api().insert_poll(chat, &spec.question, &spec.options))
            .map(|id| Opened {
                mode: Mode::Native,
                platform_id: Some(id),
            })
            .map_err(|e| Missing::new("failed", e))
    }

    /// Closes YouTube poll `id` now; its final tally when YouTube gave one. Blocks.
    pub fn youtube_poll_close(&self, id: &str) -> Result<Option<Vec<u64>>, String> {
        self.on_youtube(|s| s.api().close_poll(id))
            .map(|c| (!c.is_empty()).then_some(c))
    }

    /// The YouTube destination's broadcast, and `f` run on it: while live, the go-live's own
    /// broadcast with the go-live's session. Off air, the broadcast the next go-live would use
    /// (`None` if one would be made), found with the stored sign-in and stream key as they are
    /// now, and refused when the signed-in channel doesn't own the key (#555).
    fn youtube<T>(
        &self,
        f: impl Fn(&youtube::Api, Option<&str>) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        let (output, key_ref) = self
            .youtube_output()
            .ok_or("no destination has [output.youtube]")?;
        if let Some(l) = self.youtube_live()
            && l.output == output
        {
            return f(&l.session.api(), Some(&l.broadcast));
        }
        let key = crate::secrets::resolve(&key_ref)?;
        self.on_youtube(|s| {
            let b = s
                .inspect(&key, &key_ref)
                .map_err(|e| e.message().to_string())?;
            f(&s.api(), b.as_ref().map(|b| b.id.as_str()))
        })
    }

    /// What's kept for the next go-live's broadcast, shown like a broadcast's info.
    fn pending_json(&self) -> Value {
        let p = self
            .youtube_pending
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default();
        json!({
            "broadcast": null,
            "pending": true,
            "title": p.title.unwrap_or_default(),
            "description": p.description.unwrap_or_default(),
            "privacy": p.privacy.unwrap_or_default(),
            "tags": p.tags.unwrap_or_default(),
            "category": p.category.unwrap_or_default(),
        })
    }
}

impl Platforms {
    /// Every platform's stream info. Without `ask_youtube`, YouTube's part is what's kept for the
    /// next go-live, and YouTube isn't called.
    fn info(&self, ask_youtube: bool) -> Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "twitch".into(),
            match self.twitch(twitch::Api::channel) {
                Ok(c) => json!(c),
                Err(e) => json!({ "error": e }),
            },
        );
        if let Some((output, _)) = &self.youtube_output() {
            let mut yt = if ask_youtube {
                self.youtube(|api, id| match id {
                    Some(id) => api.info(id).map(|i| json!(i)),
                    None => Ok(self.pending_json()),
                })
                .unwrap_or_else(|e| json!({ "error": e }))
            } else {
                self.pending_json()
            };
            yt["output"] = json!(output);
            out.insert("youtube".into(), yt);
        }
        if !self.presets.is_empty() {
            out.insert("presets".into(), self.presets_json());
        }
        Value::Object(out)
    }

    /// Applies `change` ([`castwright_api::StreamInfo::set`]). Without `ask_youtube`, a YouTube
    /// change is kept for the next go-live, and YouTube isn't called.
    fn change(&self, change: Value, ask_youtube: bool) -> Result<Value, String> {
        let Value::Object(mut by_platform) = change else {
            return Err("expected {\"twitch\": {…}, \"youtube\": {…}}".into());
        };
        // A preset fills in what the change doesn't give.
        if let Some(id) = by_platform.remove("preset") {
            let id = id.as_str().ok_or("`preset` is a preset's id")?;
            let Value::Object(from_preset) = self.preset_change(id, &self.preset_platforms())?
            else {
                unreachable!("a preset's change is an object")
            };
            for (platform, fields) in from_preset {
                match (by_platform.get_mut(&platform), fields) {
                    (Some(Value::Object(given)), Value::Object(fields)) => {
                        for (k, v) in fields {
                            given.entry(k).or_insert(v);
                        }
                    }
                    (Some(_), _) => {}
                    (None, fields) => {
                        by_platform.insert(platform, fields);
                    }
                }
            }
            if by_platform.is_empty() {
                return Err(format!(
                    "preset `{id}` has nowhere to go: sign in to Twitch \
                     (`castwright-engine twitch-login`) or add [output.youtube]"
                ));
            }
        }
        // Check everything before changing anything.
        let mut tw = None;
        let mut yt = None;
        for (platform, fields) in by_platform {
            match platform.as_str() {
                "twitch" => {
                    let u: twitch::Update =
                        serde_json::from_value(fields).map_err(|e| format!("twitch: {e}"))?;
                    u.check().map_err(|e| format!("twitch: {e}"))?;
                    tw = Some(u);
                }
                "youtube" => {
                    let u: youtube::InfoUpdate =
                        serde_json::from_value(fields).map_err(|e| format!("youtube: {e}"))?;
                    u.check().map_err(|e| format!("youtube: {e}"))?;
                    yt = Some(u);
                }
                other => {
                    return Err(format!(
                        "no platform `{other}` (`twitch` and `youtube` are)"
                    ));
                }
            }
        }
        if let Some(u) = &tw {
            self.twitch(|api| api.update(u))
                .map_err(|e| format!("twitch: {e}"))?;
        }
        if let Some(u) = &yt {
            // Nothing to rename yet: keep it for the broadcast going live makes.
            let keep = || {
                let mut pending = self.youtube_pending.lock().unwrap();
                pending.get_or_insert_with(Default::default).merge(u);
                Ok(())
            };
            if ask_youtube {
                self.youtube(|api, id| match id {
                    Some(id) => api.update_info(id, u).map(drop),
                    None => keep(),
                })
            } else if self.off {
                Err(crate::secrets::PLATFORMS_OFF.into())
            } else if self.youtube_output().is_none() {
                Err("no destination has [output.youtube]".into())
            } else {
                keep()
            }
            .map_err(|e: String| format!("youtube: {e}"))?;
        }
        Ok(self.info(ask_youtube))
    }
}

impl castwright_api::StreamInfo for Platforms {
    fn write_vod_chapters(&self, video_id: &str, chapters: &str) -> Result<bool, String> {
        self.on_youtube(|s| s.api().write_chapters(video_id, chapters))
    }

    fn get(&self) -> Value {
        self.info(true)
    }

    fn set(&self, change: Value) -> Result<Value, String> {
        self.change(change, true)
    }

    fn get_off_air(&self) -> Value {
        self.info(false)
    }

    fn set_off_air(&self, change: Value) -> Result<Value, String> {
        self.change(change, false)
    }
}

/// Stream markers on the platforms (#687): Twitch's own, over Helix.
impl castwright_api::markers::MarkerPlatforms for Platforms {
    fn twitch_marker(&self, note: Option<&str>) -> TwitchResult {
        Platforms::twitch_marker(self, note)
    }
}

/// Twitch ad breaks (#870): the schedule and snoozing, over Helix.
impl castwright_api::ads::AdPlatforms for Platforms {
    fn scopes(&self) -> Result<(), String> {
        self.twitch_ad_scopes()
    }

    fn schedule(&self) -> Result<castwright_core::ads::AdSchedule, castwright_core::ads::AdError> {
        self.twitch_ad_schedule()
    }

    fn snooze(&self) -> Result<castwright_core::ads::Snoozed, castwright_core::ads::AdError> {
        self.twitch_ad_snooze()
    }
}

/// End stream's raid step (#878): Twitch's Start a Raid, over Helix.
impl castwright_api::end_stream::RaidPlatform for Platforms {
    fn raid(&self, login: &str) -> Result<(), String> {
        self.twitch_raid(login)
    }

    fn cancel_raid(&self) -> Result<(), String> {
        self.twitch_raid_cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_api::StreamInfo as _;

    #[test]
    fn bad_changes_are_refused_before_asking_anyone() {
        let p = Platforms::new(Some(("yt".into(), "env:CW_NO_SUCH_KEY".into())));
        assert!(p.set(json!("x")).unwrap_err().contains("expected"));
        assert!(
            p.set(json!({"mixer": {}}))
                .unwrap_err()
                .contains("no platform `mixer`")
        );
        let e = p
            .set(json!({"twitch": {"tags": ["Board Repair"]}}))
            .unwrap_err();
        assert!(e.starts_with("twitch: ") && e.contains("no spaces"), "{e}");
        let e = p.set(json!({"twitch": {"titel": "x"}})).unwrap_err();
        assert!(e.contains("titel"), "{e}");
        // A bad YouTube field stops the Twitch change too: nothing is half-applied.
        let e = p
            .set(json!({"twitch": {"title": "ok"}, "youtube": {"privacy": "friends"}}))
            .unwrap_err();
        assert!(e.starts_with("youtube: ") && e.contains("friends"), "{e}");
    }

    #[test]
    fn youtube_shows_only_with_a_youtube_destination() {
        assert!(Platforms::default().youtube(|_, _| Ok(())).is_err());
        let e = Platforms::new(Some(("yt".into(), "env:CW_NO_SUCH_KEY".into())))
            .youtube(|_, _| Ok(()))
            .unwrap_err();
        assert!(
            e.contains("CW_NO_SUCH_KEY"),
            "the key is resolved first: {e}"
        );
    }

    fn presets() -> Vec<Preset> {
        toml::from_str::<toml::Table>(
            r#"
            [[preset]]
            id = "repair"
            name = "Board repair"
            title = "Fixing a {{job.device}} for {{job.customer}}"
            [preset.youtube]
            privacy = "lunch"
            "#,
        )
        .unwrap()["preset"]
            .clone()
            .try_into()
            .unwrap()
    }

    #[test]
    fn presets_fill_from_on_air_keys_only() {
        let data = Arc::new(DataStore::default());
        data.set("job.device", json!("MacBook"), "test").unwrap();
        data.set("job.customer", json!("Pat"), "test").unwrap();
        let p = Platforms::new(None).with_presets(presets(), Some(data));
        assert_eq!(
            p.preset_change("repair", &["twitch"]).unwrap(),
            json!({"twitch": {"title": "Fixing a MacBook for"}})
        );
        assert_eq!(
            p.presets_json(),
            json!([{"id": "repair", "name": "Board repair", "off_air": ["job.customer"]}])
        );
        let e = p.preset_change("talk", &["twitch"]).unwrap_err();
        assert!(e.contains("there's repair"), "{e}");
    }

    #[test]
    fn a_preset_is_checked_like_any_change() {
        let p = Platforms::new(Some(("yt".into(), "env:CW_NO_SUCH_KEY".into())))
            .with_presets(presets(), None);
        let e = p.set(json!({"preset": "repair"})).unwrap_err();
        assert!(e.starts_with("youtube: ") && e.contains("lunch"), "{e}");
        // What the change gives wins over the preset.
        let e = p
            .set(json!({"preset": "repair", "youtube": {"privacy": "friends"}}))
            .unwrap_err();
        assert!(e.contains("friends"), "{e}");
    }

    #[test]
    fn pending_youtube_changes_show_as_the_next_broadcast() {
        let pending = PendingYouTube::default();
        let p = Platforms::new(None).with_youtube_pending(pending.clone());
        assert_eq!(p.pending_json()["title"], "");
        let mut u = youtube::InfoUpdate {
            title: Some("Fixing a MacBook".into()),
            privacy: Some("unlisted".into()),
            ..Default::default()
        };
        pending
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .merge(&u);
        u.title = None;
        u.privacy = Some("public".into());
        pending.lock().unwrap().as_mut().unwrap().merge(&u);
        let shown = p.pending_json();
        assert_eq!(shown["pending"], true);
        assert_eq!(shown["title"], "Fixing a MacBook");
        assert_eq!(shown["privacy"], "public");
    }

    #[test]
    fn only_a_refused_session_signs_in_again() {
        assert!(expired("YouTube liveBroadcasts: Invalid Credentials"));
        assert!(expired("Twitch channels: Invalid OAuth token"));
        assert!(!expired("Twitch has no category called `x`"));
        let slot = Mutex::new(Some(1));
        let tries = std::cell::Cell::new(0);
        let r = with(
            &slot,
            || Ok(2),
            |n: &i32| {
                tries.set(tries.get() + 1);
                if *n == 1 {
                    Err("HTTP 401".into())
                } else {
                    Ok(*n)
                }
            },
        );
        assert_eq!(r, Ok(2));
        assert_eq!(tries.get(), 2);
        assert_eq!(*slot.lock().unwrap(), Some(2));
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The stream's title, category and tags on the platforms (§2.21, castwright/castwright#88), for
//! the API's `/stream-info`: Twitch's channel info through [`crate::twitch`], and on YouTube the
//! broadcast the next go-live uses, through [`crate::youtube`]. A `[[preset]]` from the config
//! fills in a change, with `{{key}}`s taken from the data channel's on-air keys only.

use castwright_core::polls::{Missing, Mode, Opened, PollSpec};
use std::sync::{Arc, Mutex};

use castwright_core::data::DataStore;
use castwright_core::presets::Preset;

use serde_json::{Value, json};

use crate::{twitch, youtube};

/// The platforms, each signed in once and kept: signing in refreshes a token (Twitch's
/// rotates), so it's done again only when a platform stops taking the session.
#[derive(Default)]
pub struct Platforms {
    twitch: Mutex<Option<twitch::Api>>,
    youtube: Mutex<Option<youtube::Api>>,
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

/// Signs in to YouTube, and says whether there's a sign-in stored.
#[derive(Clone)]
pub struct YouTubeSource {
    pub connect: Arc<dyn Fn() -> Result<youtube::Api, String> + Send + Sync>,
    pub stored: Arc<dyn Fn() -> bool + Send + Sync>,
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
fn expired(e: &str) -> bool {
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

    fn youtube_connect(&self) -> Result<youtube::Api, String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        match &self.youtube_source {
            Some(s) => (s.connect)(),
            None => youtube::Api::connect(),
        }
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

    /// Look up the YouTube sign-in, if one is stored: who it is and what it was granted, for
    /// [`Self::youtube_status`]. Blocks; one quota unit. `None` when not signed in or YouTube
    /// can't be reached. The answer is the channel's title.
    pub fn check_youtube(&self) -> Option<String> {
        let stored = self.youtube_stored();
        *self.youtube_stored.lock().unwrap() = Some(stored);
        if !stored {
            *self.youtube_account.lock().unwrap() = None;
            return None;
        }
        let r = with(
            &self.youtube,
            || self.youtube_connect(),
            |api| Ok((api.channel_info()?, api.scopes().to_vec())),
        );
        match r {
            Ok(((channel_id, title), scopes)) => {
                *self.youtube_account.lock().unwrap() = Some(YouTubeAccount {
                    channel_id,
                    title: title.clone(),
                    scopes,
                });
                Some(title)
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
        with(
            &self.youtube,
            || self.youtube_connect(),
            |api| api.insert_poll(chat, &spec.question, &spec.options),
        )
        .map(|id| Opened {
            mode: Mode::Native,
            platform_id: Some(id),
        })
        .map_err(|e| Missing::new("failed", e))
    }

    /// Closes YouTube poll `id` now; its final tally when YouTube gave one. Blocks.
    pub fn youtube_poll_close(&self, id: &str) -> Result<Option<Vec<u64>>, String> {
        with(
            &self.youtube,
            || self.youtube_connect(),
            |api| api.close_poll(id),
        )
        .map(|c| (!c.is_empty()).then_some(c))
    }

    /// The broadcast the next go-live uses on the YouTube destination (`None` if there isn't
    /// one yet), and `f` run on it.
    fn youtube<T>(
        &self,
        f: impl Fn(&youtube::Api, Option<&str>) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.off {
            return Err(crate::secrets::PLATFORMS_OFF.into());
        }
        let (_, key_ref) = self
            .youtube_output()
            .ok_or("no destination has [output.youtube]")?;
        let key = crate::secrets::resolve(&key_ref)?;
        with(
            &self.youtube,
            || self.youtube_connect(),
            |api| {
                let b = api.inspect(&key)?;
                f(api, b.as_ref().map(|b| b.id.as_str()))
            },
        )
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

impl castwright_api::StreamInfo for Platforms {
    fn get(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "twitch".into(),
            match self.twitch(twitch::Api::channel) {
                Ok(c) => json!(c),
                Err(e) => json!({ "error": e }),
            },
        );
        if let Some((output, _)) = &self.youtube_output() {
            let mut yt = match self.youtube(|api, id| match id {
                Some(id) => api.info(id).map(|i| json!(i)),
                None => Ok(self.pending_json()),
            }) {
                Ok(i) => i,
                Err(e) => json!({ "error": e }),
            };
            yt["output"] = json!(output);
            out.insert("youtube".into(), yt);
        }
        if !self.presets.is_empty() {
            out.insert("presets".into(), self.presets_json());
        }
        Value::Object(out)
    }

    fn set(&self, change: Value) -> Result<Value, String> {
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
            self.youtube(|api, id| match id {
                Some(id) => api.update_info(id, u).map(drop),
                None => {
                    // Nothing to rename yet: keep it for the broadcast going live makes.
                    let mut pending = self.youtube_pending.lock().unwrap();
                    pending.get_or_insert_with(Default::default).merge(u);
                    Ok(())
                }
            })
            .map_err(|e| format!("youtube: {e}"))?;
        }
        Ok(castwright_api::StreamInfo::get(self))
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

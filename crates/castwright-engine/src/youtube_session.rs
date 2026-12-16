// SPDX-License-Identifier: AGPL-3.0-or-later
//! One YouTube sign-in per go-live, checked against the stream key (castwright/castwright#555).
//!
//! The stream key's channel is the single source of truth. Every go-live, and every off-air
//! stream info call, reads the sign-in and the stream key from the keyring together, finds the
//! key's `liveStream` among the signed-in channel's streams, and refuses YouTube when the
//! channel doesn't own it. Before this, a key switched while the engine ran sent video to the
//! new channel while stream info, polls and `status` kept the sign-in from engine start.
//!
//! A [`Session`] is that sign-in: one [`Api`] and the channel it's signed in as. The go-live's
//! session serves the broadcast lookup, the on-air loop, the live chat and counts readers,
//! polls, stream info, removals and the Super Chat backfill alike. Nothing keeps its own.

use std::sync::{Arc, Mutex};

use crate::youtube::{Api, Broadcast, Template};

/// Signs in with whatever is stored now: [`Api::connect`] in the engine, a stand-in in tests.
pub type SignIn = Arc<dyn Fn() -> Result<Api, String> + Send + Sync>;

/// The keyring's sign-in, read again on every call.
pub fn keyring() -> SignIn {
    Arc::new(Api::connect)
}

/// A YouTube channel.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Channel {
    pub id: String,
    pub title: String,
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.title, self.id)
    }
}

/// A signed-in YouTube session: one [`Api`], the channel it's signed in as, and how to sign in
/// again if YouTube stops taking it.
pub struct Session {
    api: Mutex<Arc<Api>>,
    channel: Channel,
    sign_in: SignIn,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// Why a destination can't go live on YouTube with this session.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyError {
    /// The key isn't one of the signed-in channel's: going live would send video to one
    /// channel while chat, stream info and polls follow another. YouTube refuses to go live.
    Mismatch(String),
    /// Anything else (the key won't resolve, YouTube can't be reached): the push goes out
    /// anyway, as it always has.
    Other(String),
}

impl KeyError {
    pub fn message(&self) -> &str {
        match self {
            Self::Mismatch(m) | Self::Other(m) => m,
        }
    }
}

impl Session {
    /// Sign in with `sign_in` and ask YouTube which channel that is (1 unit).
    pub fn open(sign_in: SignIn) -> Result<Arc<Self>, String> {
        let api = sign_in()?;
        Self::with_api(api, sign_in)
    }

    /// A session around `api`, already signed in with `sign_in`.
    pub fn with_api(api: Api, sign_in: SignIn) -> Result<Arc<Self>, String> {
        let (id, title) = api.channel_info()?;
        if id.is_empty() {
            return Err(
                "the YouTube sign-in has no channel: sign in with a Google account that has one"
                    .into(),
            );
        }
        Ok(Arc::new(Self {
            api: Mutex::new(Arc::new(api)),
            channel: Channel { id, title },
            sign_in,
        }))
    }

    /// The channel this session is signed in as.
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The session's [`Api`]. It renews its own token (#528), so it lasts the whole go-live.
    pub fn api(&self) -> Arc<Api> {
        self.api.lock().unwrap().clone()
    }

    /// Sign in again with what's stored now, for when YouTube stopped taking the session. It
    /// must be the same channel: a sign-in switched to another channel mid-stream waits for
    /// the next go-live, so one go-live never mixes two channels.
    pub fn reconnect(&self) -> Result<Arc<Api>, String> {
        let api = (self.sign_in)()?;
        let (id, title) = api.channel_info()?;
        if id != self.channel.id {
            return Err(format!(
                "the YouTube sign-in changed to {} mid-stream; this go-live stays on {} until the next one",
                Channel { id, title },
                self.channel
            ));
        }
        let api = Arc::new(api);
        *self.api.lock().unwrap() = api.clone();
        Ok(api)
    }

    /// How the live chat and counts readers sign in: the session's own [`Api`] the first time,
    /// and [`Self::reconnect`] after that (a refused token, or a new sign-in from the desk).
    pub fn connector(self: &Arc<Self>) -> crate::youtube_chat::Connect {
        let me = self.clone();
        let first = std::sync::atomic::AtomicBool::new(true);
        Arc::new(move || {
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                Ok(me.api())
            } else {
                me.reconnect()
            }
        })
    }

    /// The signed-in channel's `liveStream` for `key` (the destination's stream key, read from
    /// `key_ref`), or why it can't go live: [`KeyError::Mismatch`] when the channel doesn't
    /// own that key. The message names the signed-in channel, and the key's own channel when
    /// this engine has seen it on one.
    pub fn stream_for(&self, key: &str, key_ref: &str) -> Result<String, KeyError> {
        match self.api().find_stream(key) {
            Ok(Some(stream)) => {
                remember_owner(key, &self.channel);
                Ok(stream)
            }
            Ok(None) => Err(KeyError::Mismatch(mismatch(&self.channel, key, key_ref))),
            Err(e) => Err(KeyError::Other(e)),
        }
    }

    /// Find or make the broadcast for `key` on this session (see [`Api::prepare_on`]).
    pub fn prepare(
        &self,
        key: &str,
        key_ref: &str,
        template: &Template,
    ) -> Result<Broadcast, KeyError> {
        let stream = self.stream_for(key, key_ref)?;
        self.api()
            .prepare_on(&stream, template)
            .map_err(KeyError::Other)
    }

    /// What going live would use for `key` without changing anything: the bound broadcast,
    /// or `None` when one would be made.
    pub fn inspect(&self, key: &str, key_ref: &str) -> Result<Option<Broadcast>, KeyError> {
        let stream = self.stream_for(key, key_ref)?;
        self.api().inspect_stream(&stream).map_err(KeyError::Other)
    }
}

/// The refusal for a key the signed-in channel doesn't own.
fn mismatch(signed_in: &Channel, key: &str, key_ref: &str) -> String {
    let owner = match owner_of(key) {
        Some(o) if o.id != signed_in.id => format!(" It's {o}'s key."),
        _ => String::new(),
    };
    format!(
        "YouTube is signed in as {signed_in}, but the stream key in `{key_ref}` isn't one of its stream keys.{owner} \
         Going live there would send video to one channel while chat and stream info follow another. \
         Sign in as the channel that owns the key (Accounts in the booth, or `castwright-engine youtube-login`), \
         or put {}'s stream key in `{key_ref}`",
        signed_in.title
    )
}

/// The channel each stream key was last found on, in this process only, so a mismatch can say
/// whose key it is. Keys stay in memory and are never shown.
static OWNERS: Mutex<Vec<(String, Channel)>> = Mutex::new(Vec::new());

fn remember_owner(key: &str, channel: &Channel) {
    let mut o = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    o.retain(|(k, _)| k != key);
    o.push((key.to_string(), channel.clone()));
    if o.len() > 16 {
        o.remove(0);
    }
}

fn owner_of(key: &str) -> Option<Channel> {
    let o = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    o.iter().find(|(k, _)| k == key).map(|(_, c)| c.clone())
}

/// The go-live's YouTube: its session and the broadcast stream info and polls follow.
#[derive(Debug, Clone)]
pub struct Live {
    pub session: Arc<Session>,
    /// The `[output.youtube]` destination stream info shows.
    pub output: String,
    pub broadcast: String,
}

/// A line for the log about a broadcast a go-live reuses: which settings came from Studio
/// (#555). `None` for one Castwright made.
pub fn reuse_note(b: &Broadcast) -> Option<String> {
    (b.source != "created").then(|| {
        format!(
            "privacy={} latency={} monitor_stream={} auto_stop={}",
            or_unknown(&b.privacy),
            or_unknown(&b.latency),
            b.monitor,
            b.auto_stop
        )
    })
}

fn or_unknown(s: &str) -> &str {
    if s.is_empty() { "?" } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: &str, title: &str) -> Channel {
        Channel {
            id: id.into(),
            title: title.into(),
        }
    }

    #[test]
    fn a_mismatch_names_the_signed_in_channel_and_the_keys_own_when_known() {
        let yolo = ch("UC-yolo", "YOLO");
        let cupp = ch("UC-cupp", "IamMrCupp");
        let m = mismatch(&yolo, "key-555-a", "keyring:castwright/youtube");
        assert!(m.contains("signed in as YOLO (UC-yolo)"), "{m}");
        assert!(m.contains("`keyring:castwright/youtube`"), "{m}");
        assert!(!m.contains("key-555-a"), "the key itself never shows: {m}");
        assert!(!m.contains("It's"), "{m}");
        remember_owner("key-555-a", &cupp);
        let m = mismatch(&yolo, "key-555-a", "keyring:castwright/youtube");
        assert!(m.contains("It's IamMrCupp (UC-cupp)'s key."), "{m}");
        // The key's own channel isn't news when it's the signed-in one.
        let m = mismatch(&cupp, "key-555-a", "env:K");
        assert!(!m.contains("It's"), "{m}");
    }

    #[test]
    fn a_reused_broadcast_says_where_its_settings_came_from() {
        let mut b = Broadcast {
            id: "B".into(),
            title: "probe".into(),
            stream_id: "S".into(),
            source: "scheduled",
            auto_stop: false,
            monitor: true,
            privacy: "unlisted".into(),
            latency: "normal".into(),
        };
        assert_eq!(
            reuse_note(&b).unwrap(),
            "privacy=unlisted latency=normal monitor_stream=true auto_stop=false"
        );
        b.source = "created";
        assert_eq!(reuse_note(&b), None);
    }
}

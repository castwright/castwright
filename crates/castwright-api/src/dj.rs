// SPDX-License-Identifier: AGPL-3.0-or-later
//! DJ streams over the API (#685): what the CDJs are playing, `!id` in chat, and the set's
//! tracklist for the recap. The rules (which deck, the gate, the tracklist, cooldowns) are in
//! [`castwright_core::dj`]; the engine's listener reads the players and calls
//! [`AppState::dj_update`] about once a second.
//!
//! ```text
//! dj.get                         GET /dj
//! ← {"enabled", "running", "now_playing": <np> | null, "tracklist": [<played>, …]}
//!                                data:read (the overlay token may read it)
//! event dj.track: {"now_playing": <np> | null} when the track or deck changes
//!
//! <np>     = {"deck", "track": {"player", "slot", "kind", "id"}, "title"?, "artist"?,
//!             "bpm"?, "pitch_percent", "master", "on_air"}
//! <played> = {"at_ms", "deck", "title"?, "artist"?, "rekordbox_id", "player"}
//! ```
//!
//! Data keys for data-bound overlays, written by `dj`: `dj.playing`, `dj.deck`, `dj.title`,
//! `dj.artist`, `dj.line` (`Artist – Title`) and `dj.bpm`. They're on air by default (`dj.*`).
//!
//! **When it runs** ([`AppState::dj_should_run`]): `[dj] enabled`, and either of
//!
//! - a DJ stream: a stream is on (a stream events session is open), and its title has `[dj]
//!   title_keyword` but not `[bench] title_keyword`. The title is the one the bench's gate
//!   keeps, read again when it's over five minutes old;
//! - a radio that follows the CDJs (`now_playing = "cdj"`, #857) is connecting, live or
//!   reconnecting ([`crate::radio::Radio::follows_cdj`]), whatever the stream is doing.
//!
//! One listener serves both: it runs while either needs it and stops when neither does.
//! [`AppState::dj_wake`] tells it a radio changed, so a radio-only show starts it at once.
//!
//! **The tracklist** is one JSON-lines file per stream in `<stream events>/tracklists/`. The
//! recap reads it for chapters ([`crate::recap`]), so it reaches the YouTube chapters draft.
//! Only a DJ stream keeps one: while the listener runs for a radio alone (no stream, or a
//! stream that isn't a DJ one), the radios get the track and the `dj.*` keys follow it, but
//! nothing joins a tracklist.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use castwright_core::chat::{ChatMessage, Platform};
use castwright_core::dj::{
    DjConfig, Ids, NowPlaying, Played, Quiet, Store, Tracklist, is_id_command,
};
use serde_json::json;

use crate::bench::now_ms;
use crate::{AppState, Reply};

/// What DJ streams keep in the API's state.
#[derive(Default)]
pub(crate) struct Dj {
    pub config: DjConfig,
    pub store: Option<Arc<Store>>,
    pub ids: Mutex<Ids>,
    pub now: Mutex<Option<NowPlaying>>,
    pub tracklist: Mutex<Tracklist>,
    pub running: Mutex<bool>,
    /// The last [`AppState::dj_should_run`] ran the listener for a radio alone: no DJ stream,
    /// so no tracklist.
    pub radio_only: AtomicBool,
    /// Poked when a radio's status changes, so the listener checks again without waiting.
    pub wake: tokio::sync::Notify,
}

pub(crate) type SharedDj = Arc<Dj>;

/// The deck and track a now playing is about: a change of either is a `dj.track` event.
fn ident(
    np: &Option<NowPlaying>,
) -> Option<(u8, castwright_core::dj::packets::TrackRef, Option<String>)> {
    np.as_ref().map(|n| (n.deck, n.track, n.title.clone()))
}

impl AppState {
    /// Whether the CDJ listener should run now (see the module docs): for a DJ stream, or
    /// for a radio that follows the CDJs. With no stream open it doesn't read the title.
    pub(crate) async fn dj_should_run(&self) -> bool {
        if !self.dj.config.enabled {
            self.dj.radio_only.store(false, Ordering::SeqCst);
            return false;
        }
        let stream = self.dj_stream_on().await;
        let radio = !stream && self.radio.get().is_some_and(|r| r.follows_cdj());
        self.dj.radio_only.store(radio, Ordering::SeqCst);
        stream || radio
    }

    /// A DJ stream is on: a session is open and its title passes `[dj]`'s gate.
    async fn dj_stream_on(&self) -> bool {
        if self.open_session_id().is_none() {
            return false;
        }
        let title = self.bench_title(Platform::Twitch).await;
        self.dj
            .config
            .runs_for(title.as_deref(), &self.bench.config.title_keyword)
    }

    /// Waits until a radio's status changes (or has changed since the last wait): the
    /// listener's cue to call [`Self::dj_should_run`] again.
    pub(crate) async fn dj_wake(&self) {
        self.dj.wake.notified().await;
    }

    /// What the listener sees now: `None` when nothing's playing or it stopped. Sets the
    /// `dj.*` keys when they change, announces `dj.track`, and logs a track once it has
    /// played long enough.
    pub(crate) fn dj_update(&self, np: Option<NowPlaying>, running: bool) {
        *self.dj.running.lock().unwrap() = running;
        let changed = {
            let mut now = self.dj.now.lock().unwrap();
            let changed = ident(&now) != ident(&np);
            let keys_changed = *now != np;
            *now = np.clone();
            if keys_changed && let Some(data) = &self.data {
                for (k, v) in NowPlaying::keys(np.as_ref()) {
                    if data.get(k).map(|e| e.value) != Some(v.clone()) {
                        let _ = data.set(k, v, "dj");
                    }
                }
            }
            changed
        };
        if changed {
            // Radios that follow the CDJs push it as Now Playing (#857); never waits.
            if let Some(r) = self.radio.get() {
                r.dj_track(np.as_ref().and_then(NowPlaying::stream_title).as_deref());
            }
            self.emit("dj.track", json!({ "now_playing": np }));
        }
        let min = self.dj.config.min_play_secs * 1000;
        // Running for a radio alone: no stream to keep a tracklist for. Forgetting the track
        // means a DJ stream that opens mid-track counts it from then, as it always has.
        let for_stream = !self.dj.radio_only.load(Ordering::SeqCst);
        let played = self.dj.tracklist.lock().unwrap().observe(
            np.as_ref().filter(|_| for_stream),
            now_ms(),
            min,
        );
        if let Some(p) = played {
            self.dj_log(p);
        }
    }

    /// Adds a track to the open stream's tracklist. A failure costs the line, not the stream.
    fn dj_log(&self, p: Played) {
        tracing::info!(deck = p.deck, track = %p.line(), "dj: on air");
        let (Some(store), Some(session)) = (&self.dj.store, self.open_session_id()) else {
            return;
        };
        if let Err(e) = store.add(session, &p) {
            tracing::warn!("dj: the tracklist line wasn't saved: {e}");
        }
    }

    /// A stream's tracklist, oldest first.
    pub(crate) fn dj_tracklist(&self, session: u64) -> Vec<Played> {
        self.dj
            .store
            .as_ref()
            .and_then(|s| s.list(session).ok())
            .unwrap_or_default()
    }

    /// `dj.get` / `GET /dj`.
    pub(crate) fn dj_get(&self) -> Reply {
        let tracklist = self
            .open_session_id()
            .map(|s| self.dj_tracklist(s))
            .unwrap_or_default();
        Ok(json!({
            "enabled": self.dj.config.enabled,
            "running": *self.dj.running.lock().unwrap(),
            "now_playing": *self.dj.now.lock().unwrap(),
            "tracklist": tracklist,
        }))
    }

    /// A chat message a chat plugin published: `!id` gets its answer, in the background (the
    /// title may need reading first).
    pub(crate) fn dj_chat(&self, m: &ChatMessage) {
        if !self.dj.config.enabled || !is_id_command(&castwright_core::bench::message_text(m)) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (s, m) = (self.clone(), m.clone());
        rt.spawn(async move {
            match s.dj_command(&m).await {
                Ok(r) => {
                    #[cfg(test)]
                    s.dj_said.lock().unwrap().push(r.clone());
                    s.send_chat(r.platform, r.text);
                }
                Err(q) => tracing::debug!(?q, "dj: !id went unanswered"),
            }
        });
    }

    pub(crate) async fn dj_command(
        &self,
        m: &ChatMessage,
    ) -> Result<castwright_core::bench::Reply, Quiet> {
        let title = self.bench_title(m.platform).await;
        let np = self.dj.now.lock().unwrap().clone();
        self.dj.ids.lock().unwrap().on_chat(
            &self.dj.config,
            &self.bench.config.title_keyword,
            m,
            title.as_deref(),
            np.as_ref(),
            now_ms(),
        )
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::get;
    axum::Router::new().route(
        "/dj",
        get(|State(s): State<AppState>| async move { s.dj_get().map(Json) }),
    )
}

#[cfg(test)]
mod tests;

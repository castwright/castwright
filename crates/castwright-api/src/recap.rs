// SPDX-License-Identifier: AGPL-3.0-or-later
//! Post-stream recaps and VOD chapters over the API (#688). What a recap holds and how
//! chapters are picked is in [`castwright_core::recap`].
//!
//! ```text
//! recaps.list                     GET  /recaps
//! ← {"recaps": [{"session", "live", "started_ms", "ended_ms"?, "duration_secs",
//!                "chapters", "youtube_ok", "posted"}, …]}       (newest first, the live one on top)
//! recaps.get {session}            GET  /recaps/{session}
//! ← {"recap": {…}, "youtube_check": null | "why YouTube wouldn't take the youtube draft"}
//! recaps.edit {session, youtube?, twitch?, discord?, clear?: ["twitch", …]}
//!                                 POST /recaps/{session}     (same body, no session)
//! ← as recaps.get
//! recaps.post {session, video_id?} POST /recaps/{session}/post  {video_id?}
//! ← {"posted": [{"at_ms", "video_id", "changed"}], "errors": [{"video_id", "error"}],
//!    "recap": {…}}
//! event recap: a listing, when a stream's recap is saved, edited or posted
//! ```
//!
//! The recap's shape (for the booth, castwright/booth): `session` (the stream events session
//! id, ms), `live`, `started_ms`, `ended_ms`, `duration_secs`, `summary` {`followers`,
//! `subs`, `patrons`: {count, names: [{platform, display, anonymous?}]}, `gifters`:
//! [{platform, display, count, …}], `raiders`: [{platform, from, viewers}], `cheers`: {bits,
//! names}, `tips`: [{platform, count, money: {"USD": micros}, names}], `goals`: [{id, label?,
//! preset, window, unit, target, progress, reached}], `top_chatters`}, `not_recorded` (`[]`),
//! `chapters` [{at_secs, title, source: scene | marker | track}], `chapter_notes`,
//! `youtube_ok`, `youtube_videos`, `drafts` {youtube, twitch, discord}, `edits` (the same
//! keys, only those edited), `posted` [{at_ms, video_id, changed}], `vods` [{platform:
//! youtube | twitch, part, started_ms, duration_secs, video_ids?, chapters, chapter_notes?,
//! youtube_ok, text, gaps?: [{at_secs, off_secs, counted: kept | cut, basis: measured |
//! assumed}]}] (each platform's VODs with their own chapters from 0:00; see
//! [`castwright_core::recap::split`]).
//!
//! `summary.top_chatters` is `[{platform, display, messages}]`, most messages first, from the
//! stream's chatter counts (`<session>.chatters.json` beside the recap: who and how many, never
//! what they said; see [`castwright_core::chatters`]). Every chat message a chat plugin
//! publishes while a stream session is open is counted ([`AppState::chatters_chat`]); the
//! counts are written by [`crate::Api::chatters_tick`] when they changed, and at the end. On
//! the first tick after an engine start mid-stream, viewer points pick up who chatted
//! lately from them ([`castwright_core::points::Points::restore_chatters`], #684).
//!
//! Chapters come from the timeline's scene changes and the stream's markers ([`crate::markers`],
//! #687): each marker at the time it was dropped, titled with its note; and on a DJ stream
//! from its tracklist ([`crate::dj`], #685): each track at the time it became now playing,
//! titled `Artist – Title`.
//!
//! When things happen:
//! - **Go-live** starts the stream's timeline with the scene on program; every program switch
//!   after that is added, marked `auto` when the auto switcher or a switch rule made it. The
//!   YouTube broadcast ids are taken from the go-live and again just before it stops.
//! - **The end** (an end that ends the broadcast) works the recap out and saves it, before the
//!   goals start over, so `goals` is how they stood at the end.
//! - While live, `recaps.get` works it out fresh each time; edits are saved and kept.
//! - **Nothing posts by itself.** `recaps.post` is the only call that writes anywhere: it puts
//!   the `youtube` draft, checked against YouTube's chapter rules, into each of the stream's
//!   YouTube videos' descriptions (or the `video_id` given; a video from a later YouTube VOD
//!   after a stop gets that VOD's own chapters) through the engine
//!   ([`crate::StreamInfo::write_vod_chapters`]), inside a marked block that replaces the
//!   last one and leaves the rest of the description alone. It's refused while the stream is
//!   live. Twitch and Discord drafts are copy-ready text only.
//!
//! Reading needs `events:read` (the overlay token has it, for the recap page); editing and
//! posting need `admin`.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use castwright_core::chat::ChatMessage;
use castwright_core::chatters::Chatters;
use castwright_core::points::Wallet;
use castwright_core::recap::{
    DISCORD_MAX, Edits, GoalResult, Inputs, Listing, MAX_DESCRIPTION, Mark, Point, Posted, Recap,
    Recaps, Rules, Source, TWITCH_MAX, VodPosition, VodRules, parse_chapters,
};
use castwright_core::stream_events::{Session, Store};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::stream_events::now_ms;
use crate::{ApiError, AppState, Reply};

/// The recaps on disk, beside the stream events.
pub(crate) type SharedRecaps = Arc<Mutex<Recaps>>;

/// The open stream's chatter counts, in memory between writes.
pub(crate) type SharedChatters = Arc<Mutex<Option<Chatters>>>;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// How often old chatter counts are looked for.
const PRUNE_EVERY_MS: u64 = 60 * 60 * 1000;

/// Opens the recaps folder inside the stream events' folder. `None` (and recaps are off)
/// when it can't be made.
pub(crate) fn open(store: &Store) -> Option<SharedRecaps> {
    Recaps::open(store.dir().join("recaps"))
        .ok()
        .map(|r| Arc::new(Mutex::new(r)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionParams {
    pub session: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditParams {
    pub session: u64,
    #[serde(default)]
    pub youtube: Option<String>,
    #[serde(default)]
    pub twitch: Option<String>,
    #[serde(default)]
    pub discord: Option<String>,
    /// Drafts to put back to the generated text.
    #[serde(default)]
    pub clear: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostParams {
    pub session: u64,
    /// Write to this video instead of the ones the stream went to.
    #[serde(default)]
    pub video_id: Option<String>,
}

/// The YouTube broadcast ids in `/live`'s `youtube` list (`[{broadcast: {id}}]`).
pub(crate) fn youtube_videos(live: &Value) -> Vec<String> {
    live["youtube"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|y| y["broadcast"]["id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A plausible YouTube video id: what the Data API uses, and nothing that could reach a URL
/// as anything else.
fn valid_video_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

fn recap_json(r: &Recap) -> Value {
    json!({
        "recap": r,
        "youtube_check": parse_chapters(&r.drafts.youtube).err(),
    })
}

impl AppState {
    fn recaps(&self) -> Result<&SharedRecaps, ApiError> {
        self.recaps
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no recaps: stream events are off"))
    }

    /// Scene names and the chapter rules, from the config when the engine has one.
    fn recap_config(&self) -> (BTreeMap<String, String>, Rules) {
        match &self.editor {
            Some(e) => {
                let c = e.config();
                let names = c
                    .scenes
                    .iter()
                    .map(|s| (s.id.to_string(), s.name.clone()))
                    .collect();
                (names, Rules::from_config(&c.extra).0)
            }
            None => (BTreeMap::new(), Rules::default()),
        }
    }

    /// Stream markers (#687) for the stream `session`, as chapter points: each at the wall
    /// time it was dropped, titled with its note (or `Marker N` without one). A store that
    /// can't be read costs the marker chapters, not the recap. Takes the markers' lock, so
    /// it may run while the stream events are held (the markers never take them in the
    /// other order).
    fn recap_markers(&self, session: u64, from_ms: u64, to_ms: u64) -> Vec<Point> {
        let Some(store) = &self.markers else {
            return Vec::new();
        };
        let list = store.lock().unwrap().list(session).unwrap_or_default();
        list.into_iter()
            .filter(|m| (from_ms..=to_ms).contains(&m.at_ms))
            .map(|m| Point {
                at_ms: m.at_ms,
                title: m
                    .note
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| format!("Marker {}", m.id)),
                source: Source::Marker,
            })
            .collect()
    }

    /// How each platform's VOD treats a stop that kept the broadcast, from `[recap]`.
    fn recap_vod_rules(&self) -> VodRules {
        self.editor.as_ref().map_or_else(VodRules::default, |e| {
            VodRules::from_config(&e.config().extra).0
        })
    }

    /// Where Twitch placed the stream's markers in its VOD (#687): Twitch's own word on the
    /// VOD's timeline after a stop that kept the broadcast.
    fn recap_twitch_positions(&self, session: u64) -> Vec<VodPosition> {
        let Some(store) = &self.markers else {
            return Vec::new();
        };
        let list = store.lock().unwrap().list(session).unwrap_or_default();
        list.into_iter()
            .filter_map(|m| {
                Some(VodPosition {
                    at_ms: m.at_ms,
                    position_s: m.twitch?.position_s?,
                })
            })
            .collect()
    }

    /// A DJ set's tracklist (#685) as chapter points (`Source::Track`): each track at the time
    /// it became now playing, titled `Artist – Title`. No tracklist (not a DJ stream, or DJ
    /// streams off): none.
    fn recap_tracks(&self, session: u64, from_ms: u64, to_ms: u64) -> Vec<Point> {
        self.dj_tracklist(session)
            .into_iter()
            .filter(|p| (from_ms..=to_ms).contains(&p.at_ms))
            .map(|p| Point {
                at_ms: p.at_ms,
                title: p.line(),
                source: Source::Track,
            })
            .collect()
    }

    /// Adds `mark` to the stream's timeline. A failure costs the chapters, not the stream.
    fn recap_mark(&self, session: u64, mark: &Mark) {
        let Some(r) = &self.recaps else { return };
        if let Err(e) = r.lock().unwrap().mark(session, mark) {
            self.emit(
                "stream.error",
                json!({ "error": format!("recap timeline: {e}") }),
            );
        }
    }

    /// The open stream's id, if one is open.
    pub(crate) fn open_session_id(&self) -> Option<u64> {
        self.stream_events
            .as_ref()
            .and_then(|s| s.lock().unwrap().session().map(|s| s.id))
    }

    /// Go-live: the timeline starts (or carries on) with the scene on program.
    pub(crate) fn recap_live(&self, session: u64) {
        let scene = self
            .program
            .as_ref()
            .map(|p| p.current())
            .filter(|s| !s.is_empty());
        self.recap_mark(
            session,
            &Mark::Live {
                at_ms: now_ms(),
                scene,
            },
        );
    }

    /// A stop that keeps the broadcast.
    pub(crate) fn recap_off(&self, session: u64) {
        self.recap_mark(session, &Mark::Off { at_ms: now_ms() });
    }

    /// Program switched to `scene`; `auto` when the engine did it by itself.
    pub(crate) fn recap_scene(&self, scene: &str, auto: bool) {
        if self.recaps.is_none() {
            return;
        }
        if let Some(id) = self.open_session_id() {
            self.recap_mark(
                id,
                &Mark::Scene {
                    at_ms: now_ms(),
                    scene: scene.to_owned(),
                    auto,
                },
            );
        }
    }

    /// The YouTube videos the open stream goes to.
    pub(crate) fn recap_videos(&self, ids: &[String]) {
        if ids.is_empty() || self.recaps.is_none() {
            return;
        }
        let Some(session) = self.open_session_id() else {
            return;
        };
        let known = self.recaps().map_or_else(
            |_| Vec::new(),
            |r| r.lock().unwrap().timeline(session).videos_since_live(),
        );
        for id in ids.iter().filter(|id| !known.contains(id)) {
            self.recap_mark(
                session,
                &Mark::Video {
                    at_ms: now_ms(),
                    id: id.clone(),
                },
            );
        }
    }

    fn recap_goals(&self, store: &Store) -> Vec<GoalResult> {
        self.goals
            .as_ref()
            .map(|g| {
                g.lock()
                    .unwrap()
                    .view(store)
                    .iter()
                    .map(GoalResult::of)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The recap of `session` (the store's open one) as it stands, with the saved edits.
    fn recap_compose(&self, store: &Store, session: &Session) -> Option<Recap> {
        let recaps = self.recaps.as_ref()?.lock().unwrap();
        let timeline = recaps.timeline(session.id);
        let previous = recaps.load(session.id);
        drop(recaps);
        let (names, rules) = self.recap_config();
        let chatters = rules
            .count_chatters
            .then(|| self.recap_chatters(session.id))
            .flatten();
        let now = now_ms();
        let from = timeline.started_ms().unwrap_or(session.id);
        let to = timeline.ended_ms().unwrap_or(now);
        Some(Recap::compose(
            Inputs {
                session,
                timeline: &timeline,
                goals: self.recap_goals(store),
                markers: self.recap_markers(session.id, from, to),
                tracks: self.recap_tracks(session.id, from, to),
                chatters: chatters.as_ref(),
                scene_names: &names,
                rules: &rules,
                now_ms: now,
                vod_rules: &self.recap_vod_rules(),
                twitch_positions: self.recap_twitch_positions(session.id),
            },
            previous.as_ref(),
        ))
    }

    /// The end of the stream, called while its session is still open and before the goals
    /// start over: the timeline ends, and the recap is worked out and saved.
    pub(crate) fn recap_end(&self, store: &Store) {
        let (Some(recaps), Some(session)) = (&self.recaps, store.session()) else {
            return;
        };
        self.recap_mark(session.id, &Mark::End { at_ms: now_ms() });
        self.chatters_save(Some(session.id));
        let Some(r) = self.recap_compose(store, session) else {
            return;
        };
        match recaps.lock().unwrap().save(&r) {
            Ok(()) => self.emit("recap", json!(Listing::of(&r))),
            Err(e) => self.emit(
                "stream.error",
                json!({ "error": format!("recap not saved: {e}") }),
            ),
        }
    }

    // ---- chatters (#688, #684) ----

    /// The stream `session`'s chatter counts: the live ones in memory, else what's on disk.
    fn recap_chatters(&self, session: u64) -> Option<Chatters> {
        if let Some(c) = self
            .chatters
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| c.session() == session)
        {
            return Some(c.clone());
        }
        self.recaps.as_ref()?.lock().unwrap().load_chatters(session)
    }

    /// Makes the counts in memory the open stream's. When the open stream changed: the old
    /// counts are saved if they changed, and the new stream's are read from disk (an engine
    /// start mid-stream) or start empty. Counts read from disk also tell viewer points who
    /// chatted lately, so they keep earning after a restart. Never holds the stream events'
    /// lock while it takes the counts', and lets go of the counts before it takes the points'.
    ///
    /// With `[recap] count_chatters = false` there are no counts: what's in memory is dropped
    /// unsaved, and nothing is read from disk or handed to points.
    pub(crate) fn chatters_sync(&self) {
        let Some(recaps) = &self.recaps else { return };
        if !self.recap_config().1.count_chatters {
            *self.chatters.lock().unwrap() = None;
            return;
        }
        let open = self.open_session_id();
        let restored = {
            let mut cur = self.chatters.lock().unwrap();
            if cur.as_ref().map(Chatters::session) == open {
                return;
            }
            if let Some(old) = cur.as_mut().filter(|c| c.dirty())
                && let Err(e) = recaps.lock().unwrap().save_chatters(old)
            {
                tracing::warn!("chatters not saved: {e}");
            }
            let loaded = open.and_then(|id| recaps.lock().unwrap().load_chatters(id));
            let restored = loaded.as_ref().map(|c| {
                c.iter()
                    .map(|c| {
                        (
                            Wallet::new(c.platform, &c.user_id),
                            c.last_ms,
                            c.broadcaster,
                        )
                    })
                    .collect::<Vec<_>>()
            });
            *cur = loaded.or_else(|| open.map(Chatters::new));
            restored
        };
        if let (Some(list), Some(points)) = (restored, &self.points) {
            points.lock().unwrap().restore_chatters(list);
        }
    }

    /// Counts a chat message for the open stream: who sent it, never what it said.
    pub(crate) fn chatters_chat(&self, m: &ChatMessage) {
        if self.recaps.is_none() {
            return;
        }
        self.chatters_sync();
        if let Some(c) = self.chatters.lock().unwrap().as_mut() {
            c.record(m, now_ms());
        }
    }

    /// Writes the counts if they changed: those of `session`, or with `None` whichever are in
    /// memory.
    pub(crate) fn chatters_save(&self, session: Option<u64>) {
        let Some(recaps) = &self.recaps else { return };
        // Turned off since the last sync: what was counted before that isn't written either.
        let counting = self.recap_config().1.count_chatters;
        let mut cur = self.chatters.lock().unwrap();
        if !counting {
            *cur = None;
        }
        let Some(c) = cur
            .as_mut()
            .filter(|c| c.dirty() && session.is_none_or(|s| s == c.session()))
        else {
            return;
        };
        if let Err(e) = recaps.lock().unwrap().save_chatters(c) {
            tracing::warn!("chatters not saved: {e}");
        }
    }

    /// The timer: follows the open stream, writes the counts if they changed, and once an hour
    /// deletes the ones past `[recap] keep_chatters_days`.
    pub(crate) fn chatters_tick(&self) {
        self.chatters_sync();
        self.chatters_save(None);
        self.chatters_prune(now_ms());
    }

    /// Deletes past streams' counts older than `[recap] keep_chatters_days` (0 keeps them),
    /// at most once an hour. Never the open stream's.
    pub(crate) fn chatters_prune(&self, now: u64) {
        let Some(recaps) = &self.recaps else { return };
        let days = self.recap_config().1.keep_chatters_days;
        if days == 0 || now.saturating_sub(self.chatters_pruned.load(Relaxed)) < PRUNE_EVERY_MS {
            return;
        }
        self.chatters_pruned.store(now, Relaxed);
        let open = self.open_session_id();
        let before = now.saturating_sub(days * DAY_MS);
        match recaps.lock().unwrap().prune_chatters(before, open) {
            Ok(0) => {}
            Ok(n) => tracing::info!("deleted {n} chatter counts older than {days} days"),
            Err(e) => tracing::warn!("old chatter counts not deleted: {e}"),
        }
    }

    /// The open stream's recap, worked out now, if `session` is it.
    fn live_recap(&self, session: Option<u64>) -> Option<Recap> {
        let store = self.stream_events.as_ref()?.lock().unwrap();
        let open = store.session()?;
        if session.is_some_and(|s| s != open.id) {
            return None;
        }
        self.recap_compose(&store, open)
    }

    /// The recap of `session`: the live one worked out now, else the saved one.
    fn recap(&self, session: u64) -> Result<Recap, ApiError> {
        let recaps = self.recaps()?;
        if let Some(r) = self.live_recap(Some(session)) {
            return Ok(r);
        }
        recaps
            .lock()
            .unwrap()
            .load(session)
            .ok_or_else(|| ApiError::not_found(format!("no recap for stream {session}")))
    }

    /// `recaps.list` / `GET /recaps`.
    pub(crate) fn recaps_list(&self) -> Reply {
        let recaps = self.recaps()?;
        let live = self.live_recap(None);
        let saved = recaps.lock().unwrap().list();
        let list: Vec<Listing> = live
            .iter()
            .chain(
                saved
                    .iter()
                    .filter(|r| live.as_ref().is_none_or(|l| l.session != r.session)),
            )
            .map(Listing::of)
            .collect();
        Ok(json!({ "recaps": list }))
    }

    /// `recaps.get` / `GET /recaps/{session}`.
    pub(crate) fn recaps_get(&self, p: SessionParams) -> Reply {
        Ok(recap_json(&self.recap(p.session)?))
    }

    /// `recaps.edit` / `POST /recaps/{session}`: change or clear drafts. Saved at once, and
    /// kept over the generated text until cleared.
    pub(crate) fn recaps_edit(&self, p: EditParams) -> Reply {
        for c in &p.clear {
            if !["youtube", "twitch", "discord"].contains(&c.as_str()) {
                return Err(bad(format!(
                    "`clear` takes youtube, twitch and discord, not `{c}`"
                )));
            }
        }
        if p.youtube
            .as_ref()
            .is_some_and(|s| s.len() > MAX_DESCRIPTION)
        {
            return Err(bad(format!(
                "the youtube draft is over {MAX_DESCRIPTION} bytes"
            )));
        }
        if p.twitch
            .as_ref()
            .is_some_and(|s| s.chars().count() > TWITCH_MAX)
        {
            return Err(bad(format!(
                "the twitch draft is over {TWITCH_MAX} characters, Twitch's limit for a chat message"
            )));
        }
        if p.discord
            .as_ref()
            .is_some_and(|s| s.chars().count() > DISCORD_MAX)
        {
            return Err(bad(format!(
                "the discord draft is over {DISCORD_MAX} characters, Discord's limit for a message"
            )));
        }
        let mut r = self.recap(p.session)?;
        let generated = r.generated();
        r.edit(
            Edits {
                youtube: p.youtube,
                twitch: p.twitch,
                discord: p.discord,
            },
            &p.clear,
            generated,
        );
        self.recaps()?
            .lock()
            .unwrap()
            .save(&r)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        self.emit("recap", json!(Listing::of(&r)));
        Ok(recap_json(&r))
    }

    /// `recaps.post` / `POST /recaps/{session}/post`: the one call that writes the chapters
    /// to YouTube. Blocks on YouTube, so it runs off the async workers.
    pub(crate) async fn recaps_post(&self, p: PostParams) -> Reply {
        let recaps = self.recaps()?.clone();
        if self.open_session_id() == Some(p.session) {
            return Err(conflict(
                "the stream is still live: post its chapters after it ends",
            ));
        }
        let mut r = self.recap(p.session)?;
        let videos = match &p.video_id {
            Some(id) if valid_video_id(id) => vec![id.clone()],
            Some(id) => return Err(bad(format!("`{id}` isn't a YouTube video id"))),
            None => r.youtube_videos.clone(),
        };
        if videos.is_empty() {
            return Err(conflict(
                "no YouTube video is known for this stream: pass video_id",
            ));
        }
        let si = self
            .stream_info
            .clone()
            .ok_or_else(|| ApiError::not_found("no platforms: YouTube isn't available"))?;
        // Each video gets the chapters of its own VOD: a new broadcast after a stop that kept
        // the old one starts again at 0:00.
        let texts: Vec<(String, Result<String, String>)> = videos
            .into_iter()
            .map(|v| {
                let t = r.youtube_text_for(&v);
                (v, t)
            })
            .collect();
        // Nothing YouTube would take: refused before anything is written.
        if let Some(e) = texts.iter().find_map(|(_, t)| t.as_ref().err())
            && texts.iter().all(|(_, t)| t.is_err())
        {
            return Err(conflict(format!(
                "YouTube wouldn't take these chapters: {e}"
            )));
        }
        let results = tokio::task::spawn_blocking(move || {
            texts
                .into_iter()
                .map(|(v, t)| {
                    let r = t
                        .map_err(|e| format!("YouTube wouldn't take this VOD's chapters: {e}"))
                        .and_then(|t| si.write_vod_chapters(&v, &t));
                    (v, r)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut posted = Vec::new();
        let mut errors = Vec::new();
        for (video_id, res) in results {
            match res {
                Ok(changed) => posted.push(Posted {
                    at_ms: now_ms(),
                    video_id,
                    changed,
                }),
                Err(error) => errors.push(json!({ "video_id": video_id, "error": error })),
            }
        }
        if posted.is_empty() {
            let why = errors
                .iter()
                .filter_map(|e| e["error"].as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                format!("the chapters weren't written: {why}"),
            ));
        }
        r.posted.extend(posted.iter().cloned());
        recaps
            .lock()
            .unwrap()
            .save(&r)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        self.emit("recap", json!(Listing::of(&r)));
        Ok(json!({ "posted": posted, "errors": errors, "recap": r }))
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::{get, post};

    /// The body (none is `{}`) with the path's session put in, read as `T`.
    fn with_session<T: serde::de::DeserializeOwned>(
        session: u64,
        body: &[u8],
    ) -> Result<T, ApiError> {
        let mut v: Value = if body.iter().all(u8::is_ascii_whitespace) {
            json!({})
        } else {
            serde_json::from_slice(body).map_err(|e| bad(e.to_string()))?
        };
        let Some(o) = v.as_object_mut() else {
            return Err(bad("the body must be a JSON object"));
        };
        o.insert("session".into(), json!(session));
        serde_json::from_value(v).map_err(|e| bad(e.to_string()))
    }

    axum::Router::new()
        .route(
            "/recaps",
            get(|State(s): State<AppState>| async move { s.recaps_list().map(Json) }),
        )
        .route(
            "/recaps/{session}",
            get(
                |State(s): State<AppState>, Path(session): Path<u64>| async move {
                    s.recaps_get(SessionParams { session }).map(Json)
                },
            )
            .post(
                |State(s): State<AppState>,
                 Path(session): Path<u64>,
                 body: axum::body::Bytes| async move {
                    s.recaps_edit(with_session(session, &body)?).map(Json)
                },
            ),
        )
        .route(
            "/recaps/{session}/post",
            post(
                |State(s): State<AppState>,
                 Path(session): Path<u64>,
                 body: axum::body::Bytes| async move {
                    s.recaps_post(with_session(session, &body)?).await.map(Json)
                },
            ),
        )
}

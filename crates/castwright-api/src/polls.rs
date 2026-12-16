// SPDX-License-Identifier: AGPL-3.0-or-later
//! Polls over the API (#443): one poll on Twitch and YouTube at once, one combined result.
//! The rules (limits, one at a time, chat votes, ties) are in [`castwright_core::polls`].
//!
//! ```text
//! polls.get                    GET /polls
//! ← {"poll": <poll> | null, "recent": [<poll>, …], "limits": {"question": 60, "option": 25,
//!    "min_options": 2, "max_options": 4, "min_duration_s": 15, "max_duration_s": 1800},
//!    "available": true}
//! polls.start {question, options: [2–4], duration_s}     POST /polls
//! ← {"poll": <poll>}     409 while one is open; 400 over a limit; 502 when neither
//!                        platform could open it (the message says why for each)
//! polls.end {id?}              POST /polls/end
//! ← {"poll": <poll>}     ended now on both platforms; 409 when none is open
//! event poll: {"poll": <poll>} after any change: started, counts moved, ended, a final tally
//!
//! <poll> = {"id", "question", "options": [..], "duration_s", "state": "open" | "ended",
//!           "started_ms", "ends_ms", "ended_ms"?, "counts": [combined per option], "total",
//!           "result"?: {"winners": [option index…], "tie"},
//!           "platforms": [{"platform": "twitch" | "youtube",
//!                          "state": "running" | "closed" | "missing",
//!                          "mode"?: "native" | "chat",
//!                          "missing"?: {"code", "message"}, "counts": [..]}]}
//! ```
//!
//! `missing.code` is one of `sign_in_again` (Twitch needs re-authorizing for polls),
//! `not_signed_in`, `not_live` (YouTube has no live chat), `no_chat` (Twitch can't run its own
//! polls and no chat plugin reads Twitch chat for votes), `off` and `failed`.
//! A Twitch part in `mode: "chat"` is counting `1`–`4` from the chat a plugin relays
//! (`chat.twitch`): the channel can't run native polls (they need Affiliate or Partner).
//! YouTube's counts move each time the live chat reader hears from YouTube (every ~10 s,
//! slower as the day's quota runs down), and not while it's paused for quota; its final
//! tally comes when the poll closes.
//!
//! The overlay token may read polls (`GET /polls`, `polls.get`, the `poll` event) but not
//! start or end them.

use std::sync::{Arc, Mutex, OnceLock};

use axum::http::StatusCode;
use castwright_core::polls::{
    Missing, Mode, Opened, Poll, PollError, PollSpec, PollUpdate, Polls, Side, limits_json,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

/// Opens and closes polls on the platforms. The engine implements it over Helix and the
/// YouTube Data API; tests use a fake. Both calls block.
pub trait PollPlatforms: Send + Sync {
    /// Open `spec` on `side`. A refusal says why, for the poll's `missing`.
    fn open(&self, side: Side, spec: &PollSpec) -> Result<Opened, Missing>;
    /// Close poll `platform_id` on `side` early. Returns the final counts when the platform
    /// gave them.
    fn close(&self, side: Side, platform_id: &str) -> Result<Option<Vec<u64>>, String>;
}

pub(crate) type SharedPolls = Arc<Mutex<Polls>>;
pub(crate) type SharedPollPlatforms = Arc<OnceLock<Arc<dyn PollPlatforms>>>;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndParams {
    #[serde(default)]
    pub id: Option<String>,
}

/// How long one second of a poll's timer is. Tests run the timer a hundred times faster.
#[cfg(not(test))]
const TIMER_SECOND: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(test)]
const TIMER_SECOND: std::time::Duration = std::time::Duration::from_millis(10);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn poll_error(e: PollError) -> ApiError {
    let code = match e {
        PollError::Invalid(_) => StatusCode::BAD_REQUEST,
        PollError::Busy | PollError::NotOpen => StatusCode::CONFLICT,
        PollError::NowhereToRun(_) => StatusCode::BAD_GATEWAY,
    };
    ApiError::new(code, e.to_string())
}

fn crashed(what: &str, e: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{what} the poll crashed: {e}"),
    )
}

fn view(p: Option<&Poll>) -> Value {
    p.and_then(|p| serde_json::to_value(p).ok())
        .unwrap_or(Value::Null)
}

impl AppState {
    fn poll_platforms(&self) -> Result<Arc<dyn PollPlatforms>, ApiError> {
        self.poll_platforms
            .get()
            .cloned()
            .ok_or_else(|| ApiError::not_found("polls aren't available on this engine"))
    }

    /// `polls.get` / `GET /polls`.
    pub(crate) fn polls_get(&self) -> Reply {
        let polls = self.polls.lock().unwrap();
        Ok(json!({
            "poll": view(polls.current()),
            "recent": polls.recent().into_iter().map(|p| view(Some(p))).collect::<Vec<_>>(),
            "limits": limits_json(),
            "available": self.poll_platforms.get().is_some(),
        }))
    }

    /// The `poll` event. Sent with the lock held, so two changes go out in the order they
    /// were made (sending never waits).
    fn poll_changed(&self) {
        let polls = self.polls.lock().unwrap();
        self.emit("poll", json!({ "poll": view(polls.current()) }));
    }

    /// Whether a chat plugin is set to read Twitch chat (`chat.twitch`): chat votes need one.
    fn reads_twitch_chat(&self) -> bool {
        self.with_providers(|p| {
            p.get(castwright_core::chat::Platform::Twitch.slot())
                .is_some_and(|v| {
                    v != castwright_core::plugins::OFF && v != castwright_core::plugins::ENGINE
                })
        })
    }

    /// `polls.start` / `POST /polls`: opens it on both platforms at once, then runs the timer
    /// that ends it. A task of its own: a caller that hangs up mid-start can't leave the slot
    /// taken, or polls open on the platforms that the engine never heard back about.
    pub(crate) async fn polls_start(&self, spec: PollSpec) -> Reply {
        let s = self.clone();
        tokio::spawn(async move { s.start_now(spec).await })
            .await
            .unwrap_or_else(|e| Err(crashed("starting", e)))
    }

    async fn start_now(&self, spec: PollSpec) -> Reply {
        let platforms = self.poll_platforms()?;
        let spec = self
            .polls
            .lock()
            .unwrap()
            .reserve(&spec)
            .map_err(poll_error)?;
        let asked = spec.clone();
        let outcomes = tokio::task::spawn_blocking(move || {
            std::thread::scope(|s| {
                let both: Vec<_> = Side::ALL
                    .iter()
                    .map(|side| {
                        let (p, spec) = (&platforms, &asked);
                        (*side, s.spawn(move || p.open(*side, spec)))
                    })
                    .collect();
                both.into_iter()
                    .map(|(side, h)| {
                        let r = h
                            .join()
                            .unwrap_or_else(|_| Err(Missing::new("failed", "the call crashed")));
                        (side, r)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .await;
        let mut outcomes = match outcomes {
            Ok(o) => o,
            Err(e) => {
                self.polls.lock().unwrap().release();
                return Err(crashed("starting", e));
            }
        };
        // Chat votes come from the chat a plugin relays: with none reading Twitch chat,
        // nothing would ever count.
        if !self.reads_twitch_chat() {
            for (side, r) in &mut outcomes {
                if *side == Side::Twitch && r.as_ref().is_ok_and(|o| o.mode == Mode::Chat) {
                    *r = Err(Missing::new(
                        "no_chat",
                        "Twitch polls need Affiliate or Partner, and no chat plugin reads \
                         Twitch chat for votes instead",
                    ));
                }
            }
        }
        let (id, ends_in) = {
            let mut polls = self.polls.lock().unwrap();
            match polls.begin(spec.clone(), outcomes.clone(), now_ms()) {
                Ok(p) => (p.id.clone(), p.duration_s),
                // Only when no platform opened it: nothing to close.
                Err(e) => return Err(poll_error(e)),
            }
        };
        for (side, r) in &outcomes {
            match r {
                Ok(o) => tracing::info!(?side, mode = ?o.mode, "poll opened"),
                Err(m) => tracing::warn!(?side, code = %m.code, "poll not opened: {}", m.message),
            }
        }
        self.poll_changed();
        let timer = self.clone();
        let timer_id = id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(TIMER_SECOND * ends_in).await;
            // Already ended early, or another poll since: nothing to do.
            let _ = timer.polls_end_id(Some(&timer_id)).await;
        });
        let polls = self.polls.lock().unwrap();
        Ok(json!({ "poll": view(polls.current()) }))
    }

    /// `polls.end` / `POST /polls/end`. A task of its own, like a start, so the final tallies
    /// are kept even when the caller hangs up.
    pub(crate) async fn polls_end(&self, p: EndParams) -> Reply {
        let s = self.clone();
        tokio::spawn(async move { s.polls_end_id(p.id.as_deref()).await })
            .await
            .unwrap_or_else(|e| Err(crashed("ending", e)))
    }

    async fn polls_end_id(&self, id: Option<&str>) -> Reply {
        let to_close = {
            let mut polls = self.polls.lock().unwrap();
            polls.end(id, now_ms()).map_err(poll_error)?.to_close()
        };
        self.poll_changed();
        if let Some(platforms) = self.poll_platforms.get().cloned()
            && !to_close.is_empty()
        {
            let closed = tokio::task::spawn_blocking(move || {
                std::thread::scope(|s| {
                    let all: Vec<_> = to_close
                        .into_iter()
                        .map(|(side, pid)| {
                            let p = &platforms;
                            s.spawn(move || {
                                let r = p.close(side, &pid);
                                (side, pid, r)
                            })
                        })
                        .collect();
                    all.into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect::<Vec<_>>()
                })
            })
            .await
            .unwrap_or_default();
            let mut changed = false;
            for (side, pid, r) in closed {
                match r {
                    Ok(Some(counts)) => {
                        changed |= self.polls.lock().unwrap().update(&PollUpdate {
                            platform: side,
                            platform_id: pid,
                            counts,
                            closed: true,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(?side, "couldn't close the poll: {e}"),
                }
            }
            if changed {
                self.poll_changed();
            }
        }
        let polls = self.polls.lock().unwrap();
        Ok(json!({ "poll": view(polls.current()) }))
    }

    /// A platform's counts for the current poll (#443).
    pub(crate) fn poll_update(&self, u: &PollUpdate) {
        if self.polls.lock().unwrap().update(u) {
            self.poll_changed();
        }
    }

    /// A chat message: a vote when the open poll counts chat votes on its platform.
    pub(crate) fn poll_chat(&self, m: &castwright_core::chat::ChatMessage) {
        let side = match m.platform {
            castwright_core::chat::Platform::Twitch => Side::Twitch,
            castwright_core::chat::Platform::Youtube => Side::Youtube,
        };
        let text: String = m
            .parts
            .iter()
            .filter_map(|p| match p {
                castwright_core::chat::Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if self
            .polls
            .lock()
            .unwrap()
            .chat_vote(side, &m.user.id, &text)
        {
            self.poll_changed();
        }
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/polls",
            get(|State(s): State<AppState>| async move { s.polls_get().map(Json) }).post(
                |State(s): State<AppState>, Json(spec): Json<PollSpec>| async move {
                    s.polls_start(spec).await.map(Json)
                },
            ),
        )
        .route(
            "/polls/end",
            post(
                |State(s): State<AppState>, body: Option<Json<EndParams>>| async move {
                    s.polls_end(body.map(|b| b.0).unwrap_or_default())
                        .await
                        .map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use castwright_core::plugins::{Providers, Registry};
    use castwright_core::polls::{Missing, Mode, Opened, PollSpec, PollUpdate, Side};
    use serde_json::{Value, json};

    use super::PollPlatforms;
    use crate::auth::Role;
    use crate::scopes::Scopes;
    use crate::{Api, Controls};

    /// Platforms that open or refuse as told, and remember what they were asked.
    #[derive(Default)]
    struct Fake {
        refuse: Mutex<Vec<(Side, Missing)>>,
        chat_on_twitch: bool,
        opened: Mutex<Vec<(Side, PollSpec)>>,
        closed: Mutex<Vec<(Side, String)>>,
    }

    impl PollPlatforms for Fake {
        fn open(&self, side: Side, spec: &PollSpec) -> Result<Opened, Missing> {
            if let Some((_, m)) = self.refuse.lock().unwrap().iter().find(|(s, _)| *s == side) {
                return Err(m.clone());
            }
            self.opened.lock().unwrap().push((side, spec.clone()));
            if side == Side::Twitch && self.chat_on_twitch {
                return Ok(Opened {
                    mode: Mode::Chat,
                    platform_id: None,
                });
            }
            Ok(Opened {
                mode: Mode::Native,
                platform_id: Some(format!("{side:?}-poll")),
            })
        }

        fn close(&self, side: Side, platform_id: &str) -> Result<Option<Vec<u64>>, String> {
            self.closed
                .lock()
                .unwrap()
                .push((side, platform_id.to_string()));
            // YouTube's transition hands back the final tally; Twitch's here says nothing.
            Ok((side == Side::Youtube).then(|| vec![2, 7]))
        }
    }

    fn api(fake: Option<Arc<Fake>>) -> Api {
        api_with(fake, Providers::default())
    }

    fn api_with(fake: Option<Arc<Fake>>, providers: Providers) -> Api {
        let api = Api::new(
            Arc::new(|| json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(Registry::new(
                    None,
                    Default::default(),
                    providers,
                )))),
                ..Default::default()
            },
        );
        if let Some(f) = fake {
            api.set_poll_platforms(f);
        }
        api
    }

    fn role(id: &str, scopes: &[&str]) -> Role {
        Role::token(
            crate::tokens::Found {
                id: id.into(),
                hash: "h".into(),
                scopes: Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    async fn rpc(api: &Api, role: &Role, method: &str, params: Value) -> Value {
        api.state
            .handle(
                &json!({"id": 1, "method": method, "params": params}).to_string(),
                true,
                role,
            )
            .await
    }

    fn start(question: &str, options: &[&str], duration_s: u32) -> Value {
        json!({"question": question, "options": options, "duration_s": duration_s})
    }

    fn update(side: Side, counts: &[u64], closed: bool) -> PollUpdate {
        PollUpdate {
            platform: side,
            platform_id: format!("{side:?}-poll"),
            counts: counts.to_vec(),
            closed,
        }
    }

    #[tokio::test]
    async fn a_poll_runs_on_both_and_ends_early_with_one_result() {
        let fake = Arc::new(Fake::default());
        let api = api(Some(fake.clone()));
        let admin = Role::admin();
        let mut events = api.state.events.subscribe();

        let r = rpc(
            &api,
            &admin,
            "polls.start",
            start(" Next drop? ", &["DnB", "Dubstep"], 60),
        )
        .await;
        let poll = &r["result"]["poll"];
        assert_eq!(poll["state"], "open", "{r}");
        assert_eq!(poll["question"], "Next drop?", "trimmed");
        assert_eq!(poll["platforms"][0]["mode"], "native");
        assert_eq!(fake.opened.lock().unwrap().len(), 2, "both platforms asked");
        assert_eq!(events.try_recv().unwrap().event, "poll");

        let again = rpc(
            &api,
            &admin,
            "polls.start",
            start("Another?", &["a", "b"], 30),
        )
        .await;
        assert_eq!(again["error"]["code"], 409, "one at a time: {again}");

        api.poll_update(&update(Side::Twitch, &[4, 1], false));
        api.poll_update(&update(Side::Youtube, &[1, 3], false));
        let e = events.try_recv().unwrap();
        assert_eq!(e.event, "poll");
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        assert_eq!(got["result"]["poll"]["counts"], json!([5, 4]), "{got}");
        assert_eq!(got["result"]["limits"]["question"], 60);

        let r = rpc(&api, &admin, "polls.end", json!({})).await;
        let poll = &r["result"]["poll"];
        assert_eq!(poll["state"], "ended", "{r}");
        // Both closed early; YouTube's final tally [2, 7] replaced its running [1, 3].
        let mut closed = fake.closed.lock().unwrap().clone();
        closed.sort_by_key(|(s, _)| format!("{s:?}"));
        assert_eq!(
            closed,
            vec![
                (Side::Twitch, "Twitch-poll".to_string()),
                (Side::Youtube, "Youtube-poll".to_string())
            ]
        );
        assert_eq!(poll["counts"], json!([6, 8]));
        assert_eq!(poll["result"], json!({"winners": [1], "tie": false}));
        assert_eq!(poll["platforms"][1]["state"], "closed");

        let r = rpc(&api, &admin, "polls.end", json!({})).await;
        assert_eq!(r["error"]["code"], 409, "nothing open: {r}");
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        assert_eq!(got["result"]["recent"][0]["question"], "Next drop?");
    }

    // The clock is paused: the poll's timer fires only when the test moves the clock on, so
    // the votes below always land first, however slow the runner.
    #[tokio::test(start_paused = true)]
    async fn the_timer_ends_it_and_a_tie_is_a_tie() {
        let fake = Arc::new(Fake::default());
        let api = api(Some(fake.clone()));
        let admin = Role::admin();
        let r = rpc(&api, &admin, "polls.start", start("Tie?", &["a", "b"], 15)).await;
        assert_eq!(r["result"]["poll"]["state"], "open", "{r}");
        api.poll_update(&update(Side::Twitch, &[3, 1], false));
        api.poll_update(&update(Side::Youtube, &[0, 2], false));
        // The 15 s are up.
        tokio::time::advance(super::TIMER_SECOND * 15).await;
        // Wait for the end to finish: the platforms closed *and* YouTube's final tally merged.
        // `close` is called before its counts land, so the closed list alone isn't enough.
        // The clock is paused, so the wait is a real-time sleep on a blocking thread.
        let ended = |api: &Api| {
            let polls = api.state.polls.lock().unwrap();
            polls.open().is_none()
                && polls
                    .current()
                    .is_some_and(|p| super::view(Some(p))["counts"] == json!([5, 8]))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ended(&api) && std::time::Instant::now() < deadline {
            tokio::task::spawn_blocking(|| {
                std::thread::sleep(std::time::Duration::from_millis(10));
            })
            .await
            .unwrap();
        }
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        let poll = &got["result"]["poll"];
        assert_eq!(poll["state"], "ended", "{got}");
        assert_eq!(
            fake.closed.lock().unwrap().len(),
            2,
            "both platforms closed"
        );
        // YouTube's final [2, 7] with Twitch's [3, 1]: 5 to 8. Then Twitch's own end event.
        api.poll_update(&update(Side::Twitch, &[6, 2], true));
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        let poll = &got["result"]["poll"];
        assert_eq!(poll["counts"], json!([8, 9]));
        api.poll_update(&update(Side::Twitch, &[7, 2], true));
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        assert_eq!(
            got["result"]["poll"]["result"],
            json!({"winners": [0, 1], "tie": true})
        );
    }

    #[tokio::test]
    async fn one_platform_failing_still_runs_the_other_and_says_why() {
        let fake = Arc::new(Fake::default());
        fake.refuse.lock().unwrap().push((
            Side::Youtube,
            Missing::new("not_live", "YouTube isn't live"),
        ));
        let api = api(Some(fake.clone()));
        let admin = Role::admin();
        let r = rpc(&api, &admin, "polls.start", start("Q", &["a", "b"], 30)).await;
        let poll = &r["result"]["poll"];
        assert_eq!(poll["state"], "open", "{r}");
        assert_eq!(poll["platforms"][1]["state"], "missing");
        assert_eq!(poll["platforms"][1]["missing"]["code"], "not_live");
        rpc(&api, &admin, "polls.end", json!({})).await;

        fake.refuse.lock().unwrap().push((
            Side::Twitch,
            Missing::new("sign_in_again", "Twitch needs re-authorizing for polls"),
        ));
        let r = rpc(&api, &admin, "polls.start", start("Q", &["a", "b"], 30)).await;
        assert_eq!(r["error"]["code"], 502, "{r}");
        let msg = r["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("re-authorizing") && msg.contains("isn't live"),
            "{msg}"
        );
        // And the slot is free again.
        fake.refuse.lock().unwrap().clear();
        let r = rpc(&api, &admin, "polls.start", start("Q", &["a", "b"], 30)).await;
        assert_eq!(r["result"]["poll"]["state"], "open", "{r}");
    }

    #[tokio::test]
    async fn limits_are_checked_before_asking_anyone() {
        let fake = Arc::new(Fake::default());
        let api = api(Some(fake.clone()));
        let admin = Role::admin();
        for bad in [
            start(&"q".repeat(61), &["a", "b"], 60),
            start("q", &["a"], 60),
            start("q", &["a", "b", "c", "d", "e"], 60),
            start("q", &["a", &"o".repeat(26)], 60),
            start("q", &["a", "b"], 10),
        ] {
            let r = rpc(&api, &admin, "polls.start", bad.clone()).await;
            assert_eq!(r["error"]["code"], 400, "{bad}: {r}");
        }
        assert!(fake.opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn twitch_chat_votes_count_once_per_user() {
        let fake = Arc::new(Fake {
            chat_on_twitch: true,
            ..Fake::default()
        });
        let api = api(Some(fake));
        let admin = Role::admin();
        let r = rpc(
            &api,
            &admin,
            "polls.start",
            start("Q", &["a", "b", "c"], 60),
        )
        .await;
        assert_eq!(r["result"]["poll"]["platforms"][0]["mode"], "chat", "{r}");
        let dx = role("duplexchat", &["chat:publish"]);
        for (i, (user, text)) in [
            ("u1", "1"),
            ("u2", "2"),
            ("u1", "3"),
            ("u3", "nope"),
            ("u4", "3"),
        ]
        .iter()
        .enumerate()
        {
            let line = json!({
                "id": format!("m{i}"), "at": "2026-12-11T20:00:00Z", "platform": "twitch",
                "channel": "c", "user": {"id": user, "display": user},
                "parts": [{"type": "text", "text": text}], "kind": "chat"
            });
            let r = rpc(
                &api,
                &dx,
                "chat.publish",
                json!({"event": "chat.message", "data": line}),
            )
            .await;
            assert_eq!(r["result"]["accepted"], true, "{r}");
        }
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        assert_eq!(
            got["result"]["poll"]["platforms"][0]["counts"],
            json!([0, 1, 2]),
            "{got}"
        );
    }

    #[tokio::test]
    async fn chat_votes_need_a_plugin_reading_twitch_chat() {
        let fake = Arc::new(Fake {
            chat_on_twitch: true,
            ..Fake::default()
        });
        let mut off = Providers::default();
        off.set("chat.twitch", "off").unwrap();
        let api = api_with(Some(fake), off);
        let r = rpc(
            &api,
            &Role::admin(),
            "polls.start",
            start("Q", &["a", "b"], 30),
        )
        .await;
        let tw = &r["result"]["poll"]["platforms"][0];
        assert_eq!(tw["state"], "missing", "{r}");
        assert_eq!(tw["missing"]["code"], "no_chat");
        assert_eq!(r["result"]["poll"]["platforms"][1]["state"], "running");
    }

    #[tokio::test]
    async fn the_overlay_token_reads_polls_and_cannot_run_them() {
        let api = api(Some(Arc::new(Fake::default())));
        let overlay = role("overlay", &["events:read", "data:read"]);
        let got = rpc(&api, &overlay, "polls.get", json!({})).await;
        assert_eq!(got["result"]["poll"], Value::Null, "{got}");
        for m in ["polls.start", "polls.end"] {
            let r = rpc(&api, &overlay, m, start("Q", &["a", "b"], 30)).await;
            assert_eq!(r["error"]["code"], 403, "{m}: {r}");
        }
        let e = crate::Event {
            event: "poll",
            data: json!({}),
        };
        assert!(
            crate::ws::for_role(&e, &overlay).is_some(),
            "overlays hear `poll`"
        );
    }

    #[tokio::test]
    async fn without_the_engines_platforms_polls_are_unavailable() {
        let api = api(None);
        let admin = Role::admin();
        let got = rpc(&api, &admin, "polls.get", json!({})).await;
        assert_eq!(got["result"]["available"], false);
        let r = rpc(&api, &admin, "polls.start", start("Q", &["a", "b"], 30)).await;
        assert_eq!(r["error"]["code"], 404, "{r}");
    }
}

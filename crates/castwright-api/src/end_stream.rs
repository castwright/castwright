// SPDX-License-Identifier: AGPL-3.0-or-later
//! End stream over the API (#878): one action that runs the configured goodbye — outro scene,
//! credits, a raid, then the outputs and the recording stop. The sequence's rules are in
//! [`castwright_core::end_stream`]; this runs it.
//!
//! ```text
//! end-stream.get               GET /end-stream
//! ← <state>
//! end-stream.start             POST /end-stream
//! ← <state>    409 while one runs, or when neither live nor recording
//! end-stream.skip              POST /end-stream/skip
//! ← <state>    409 when not running, or the step is mid-action (a raid, the outputs stopping)
//! end-stream.cancel            POST /end-stream/cancel
//! ← <state>    stops here; nothing further runs, so before `stop-outputs` you stay live. A
//!              raid Twitch is still counting down is called off first (`cancelling`)
//! end-stream.raid {target}     POST /end-stream/raid
//! ← <state>    the answer to `raid = "ask"`: a Twitch login (`@name` and twitch.tv links are
//!              fine); 409 when not asking, 400 for something that isn't a login
//! end-stream.raid-skip         POST /end-stream/raid/skip
//! ← <state>    no raid this time; 409 when not asking
//! credits.rested {at_ms}       (WebSocket only; the credits page)
//! ← {"moved": bool}   the roll cued at `at_ms` came to rest
//! event end_stream: <state> after every change
//!
//! <state> = {"configured": bool, "steps": [<step>…] (as configured, or the plain stop),
//!            "run": null | {"state": "running" | "done" | "cancelled" | "failed",
//!                           "configured", "step": index | null, "cancelling": bool,
//!                           "waiting": null | "action" | "hold" | "credits-rest"
//!                                      | "raid-target" | "raid-go",
//!                           "until_ms": wall ms | null, "remaining_ms": n | null,
//!                           "started_ms", "ended_ms": ms | null,
//!                           "steps": [<step> + {"state": "pending" | "running" | "done"
//!                                     | "skipped" | "failed" | "cancelled",
//!                                     "message"?, "target"?}]}}
//! <step> = {"kind": "scene" | "hold" | "raid" | "stop-outputs" | "stop-recording",
//!           "scene"?, "hold_s"?, "until"?: "credits-rest", "max_s"?, "raid"?: "ask" | login,
//!           "timeout_s"?, "required"}
//! ```
//!
//! **Credits resting.** A `until = "credits-rest"` step sends the credits cue (`credits.roll`)
//! and waits for a credits page to call `credits.rested` with that cue's `at_ms` once the roll
//! stops (`end=stop`) or has rolled off (`end=clear`). Only the page knows its own height,
//! fonts and speed, so it says when it's done; the engine doesn't guess from the names. A page
//! that isn't open, loops, or never reports costs the step's `max_s`, never a stuck sequence.
//! The overlay token may call `credits.rested`: it can only end a wait for a roll the engine
//! cued itself.
//!
//! **Raids** go through Twitch's Start a Raid (`POST /helix/raids`, scope
//! `channel:manage:raids`). A sign-in without the scope fails the raid step with "sign in to
//! Twitch again", and the sequence carries on. Twitch then counts down 90 s before the raid
//! goes, and the step waits (`raid-go`) for its `channel.raid` event ([`crate::Api::raid_went`])
//! or [`core::RAID_GO_S`], so the outputs don't stop first (#898). Cancelling meanwhile calls
//! the raid off (`DELETE /helix/raids`).
//!
//! Every route and method needs `live:control`, except `credits.rested` (`events:read`).
//! The `run` stays after it ends, until the next start.

use std::sync::{Arc, Mutex, OnceLock};

use axum::http::StatusCode;
use castwright_core::end_stream::{
    self as core, Effect, EndStreamConfig, Next, Outcome, Run, RunError, Step,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

/// Starts and calls off raids on Twitch. The engine implements it over Helix; tests use a fake. Blocks.
pub trait RaidPlatform: Send + Sync {
    /// Raid the channel `login` from the signed-in one. An error says why (no sign-in,
    /// missing scope, no such channel, Twitch refused).
    fn raid(&self, login: &str) -> Result<(), String>;
    /// Call off the raid Twitch is counting down.
    fn cancel_raid(&self) -> Result<(), String>;
}

/// The sequence and whoever wakes its driver.
#[derive(Default)]
pub(crate) struct Shared {
    slot: Mutex<Slot>,
    raid: OnceLock<Arc<dyn RaidPlatform>>,
}

#[derive(Default)]
struct Slot {
    run: Option<Run>,
    /// The run's rev last announced.
    announced: Option<u64>,
    /// Counts starts, so a driver left over from an earlier run stops instead of driving
    /// this one.
    generation: u64,
    /// Wakes this run's driver.
    wake: Arc<tokio::sync::Notify>,
}

pub(crate) type SharedEndStream = Arc<Shared>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RaidParams {
    pub target: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestedParams {
    pub at_ms: u64,
}

/// How long one config second is. Tests run the sequence ten times faster: slow enough that the
/// raid's cap (10 s then) can't run out under a test on a busy machine.
#[cfg(not(test))]
const SECOND_MS: u64 = 1000;
#[cfg(test)]
const SECOND_MS: u64 = 100;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn run_error(e: RunError) -> ApiError {
    let code = match e {
        RunError::BadLogin(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::CONFLICT,
    };
    ApiError::new(code, e.to_string())
}

impl AppState {
    /// `[end_stream]` as it stands: the editable config's, else what the engine started with.
    fn end_stream_config(&self) -> Option<EndStreamConfig> {
        match &self.editor {
            Some(e) => e.config().end_stream,
            None => self.end_stream_config.clone(),
        }
    }

    /// The steps End stream runs now, and whether they're configured.
    fn end_stream_steps(&self) -> Result<(Vec<Step>, bool), ApiError> {
        let Some(c) = self.end_stream_config() else {
            return Ok((core::default_steps(), false));
        };
        let scenes: Vec<castwright_core::model::Id> = match &self.editor {
            Some(e) => e.config().scenes.into_iter().map(|s| s.id).collect(),
            None => self
                .program
                .as_ref()
                .map(|p| {
                    p.scenes()
                        .into_iter()
                        .map(castwright_core::model::Id::new)
                        .collect()
                })
                .unwrap_or_default(),
        };
        let refs: Vec<&castwright_core::model::Id> = scenes.iter().collect();
        c.plan(&refs)
            .map(|s| (s, true))
            .map_err(|p| ApiError::new(StatusCode::CONFLICT, p.join("; ")))
    }

    fn end_stream_state_of(&self, run: Option<&Run>) -> Value {
        let (steps, configured) = match self.end_stream_steps() {
            Ok((s, c)) => (s.iter().map(core::step_json).collect(), c),
            Err(_) => (Vec::new(), true),
        };
        json!({
            "configured": configured,
            "steps": steps,
            "run": run.map(|r| r.view(now_ms())),
        })
    }

    /// `end-stream.get` / `GET /end-stream`.
    pub(crate) fn end_stream_get(&self) -> Reply {
        let slot = self.end_stream.slot.lock().unwrap();
        Ok(self.end_stream_state_of(slot.run.as_ref()))
    }

    /// Announce the run if it changed since last time. Sent with the lock held, so changes go
    /// out in order.
    fn end_stream_announce(&self, slot: &mut Slot) {
        let rev = slot.run.as_ref().map(Run::rev);
        if rev != slot.announced {
            slot.announced = rev;
            self.emit("end_stream", self.end_stream_state_of(slot.run.as_ref()));
        }
    }

    /// `end-stream.start` / `POST /end-stream`.
    pub(crate) fn end_stream_start(&self) -> Reply {
        let live = self
            .live
            .as_ref()
            .ok_or_else(|| ApiError::not_found("no outputs configured"))?;
        if live.live_since().is_none() && live.recording_since().is_none() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "not live or recording: there's nothing to end",
            ));
        }
        let (steps, configured) = self.end_stream_steps()?;
        let mut slot = self.end_stream.slot.lock().unwrap();
        if slot.run.as_ref().is_some_and(Run::running) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "End stream is running already",
            ));
        }
        slot.run = Some(Run::new(steps, configured, now_ms(), SECOND_MS));
        slot.announced = None;
        slot.generation += 1;
        slot.wake = Arc::default();
        let (generation, wake) = (slot.generation, slot.wake.clone());
        self.end_stream_announce(&mut slot);
        let state = self.end_stream_state_of(slot.run.as_ref());
        drop(slot);
        let s = self.clone();
        tokio::spawn(async move { s.end_stream_drive(generation, wake).await });
        Ok(state)
    }

    /// Runs the sequence: does each effect outside the lock, sleeps through waits, and wakes
    /// early for a skip, a cancel, a raid target or the credits resting.
    async fn end_stream_drive(&self, generation: u64, wake: Arc<tokio::sync::Notify>) {
        loop {
            let next = {
                let mut slot = self.end_stream.slot.lock().unwrap();
                if slot.generation != generation {
                    return;
                }
                let Some(run) = slot.run.as_mut() else { return };
                let next = run.next(now_ms());
                self.end_stream_announce(&mut slot);
                next
            };
            match next {
                Next::Idle => return,
                Next::Do(effect) => {
                    let r = self.end_stream_effect(effect).await;
                    let mut slot = self.end_stream.slot.lock().unwrap();
                    if slot.generation != generation {
                        return;
                    }
                    if let Some(run) = slot.run.as_mut() {
                        run.done(r, now_ms());
                    }
                    self.end_stream_announce(&mut slot);
                }
                Next::Wait(d) => {
                    let wait = std::time::Duration::from_millis(d.unwrap_or(1000));
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = wake.notified() => {}
                    }
                }
            }
        }
    }

    fn raid_platform(&self) -> Result<Arc<dyn RaidPlatform>, String> {
        self.end_stream
            .raid
            .get()
            .cloned()
            .ok_or_else(|| "raids aren't available on this engine".into())
    }

    /// Does one effect of the sequence.
    async fn end_stream_effect(&self, effect: Effect) -> Result<Outcome, String> {
        match effect {
            Effect::Scene(scene) => self
                .switch(crate::SwitchRequest {
                    scene: scene.to_string(),
                    transition: None,
                    duration_ms: 300,
                })
                .map(|_| Outcome::default())
                .map_err(|e| e.message),
            Effect::RollCredits => {
                let v = self
                    .credits_roll(crate::credits::RollParams::default())
                    .map_err(|e| e.message)?;
                Ok(Outcome {
                    roll_at: v["at_ms"].as_u64(),
                    note: None,
                })
            }
            Effect::Raid(login) => {
                let p = self.raid_platform()?;
                tokio::task::spawn_blocking(move || p.raid(&login))
                    .await
                    .map_err(|e| format!("the raid crashed: {e}"))??;
                Ok(Outcome::note("Twitch is counting down to the raid"))
            }
            Effect::CancelRaid => {
                let p = self.raid_platform()?;
                tokio::task::spawn_blocking(move || p.cancel_raid())
                    .await
                    .map_err(|e| format!("calling off the raid crashed: {e}"))??;
                Ok(Outcome::default())
            }
            Effect::StopOutputs => {
                let live = self.live.as_ref().ok_or("no outputs configured")?;
                if live.live_since().is_none() {
                    return Ok(Outcome::note("already off air"));
                }
                self.set_live(false, true, true)
                    .await
                    .map(|_| Outcome::default())
                    .map_err(|e| e.message)
            }
            Effect::StopRecording => {
                let live = self.live.as_ref().ok_or("no outputs configured")?;
                if live.recording_since().is_none() {
                    return Ok(Outcome::note("nothing was recording"));
                }
                self.set_recording(false)
                    .await
                    .map(|_| Outcome::default())
                    .map_err(|e| e.message)
            }
        }
    }

    /// Runs `f` on the running sequence, announces the change and wakes the driver.
    fn end_stream_poke<T>(
        &self,
        f: impl FnOnce(&mut Run, u64) -> Result<T, RunError>,
    ) -> Result<(T, Value), ApiError> {
        let mut slot = self.end_stream.slot.lock().unwrap();
        let run = slot
            .run
            .as_mut()
            .ok_or_else(|| run_error(RunError::NotRunning))?;
        let out = f(run, now_ms()).map_err(run_error)?;
        self.end_stream_announce(&mut slot);
        let state = self.end_stream_state_of(slot.run.as_ref());
        slot.wake.notify_one();
        Ok((out, state))
    }

    /// `end-stream.skip` / `POST /end-stream/skip`.
    pub(crate) fn end_stream_skip(&self) -> Reply {
        self.end_stream_poke(|r, now| r.skip(now)).map(|(_, s)| s)
    }

    /// `end-stream.cancel` / `POST /end-stream/cancel`.
    pub(crate) fn end_stream_cancel(&self) -> Reply {
        self.end_stream_poke(|r, now| r.cancel(now)).map(|(_, s)| s)
    }

    /// `end-stream.raid` / `POST /end-stream/raid`.
    pub(crate) fn end_stream_raid(&self, p: RaidParams) -> Reply {
        self.end_stream_poke(|r, now| r.raid_target(&p.target, now))
            .map(|(_, s)| s)
    }

    /// `end-stream.raid-skip` / `POST /end-stream/raid/skip`.
    pub(crate) fn end_stream_raid_skip(&self) -> Reply {
        self.end_stream_poke(|r, now| r.raid_skip(now))
            .map(|(_, s)| s)
    }

    /// `credits.rested`: a credits page's roll came to rest.
    pub(crate) fn credits_rested(&self, p: RestedParams) -> Reply {
        let mut slot = self.end_stream.slot.lock().unwrap();
        let moved = slot
            .run
            .as_mut()
            .is_some_and(|r| r.credits_rested(p.at_ms, now_ms()));
        if moved {
            self.end_stream_announce(&mut slot);
            slot.wake.notify_one();
        }
        Ok(json!({ "moved": moved }))
    }
}

impl crate::Api {
    /// Hands the API what starts Twitch raids. Only the first call counts; without one, a
    /// raid step fails and the sequence carries on.
    pub fn set_raid_platform(&self, p: Arc<dyn RaidPlatform>) {
        let _ = self.state.end_stream.raid.set(p);
    }

    /// Twitch says a raid from this channel to `login` went: End stream's raid step, if it
    /// was its raid, moves on.
    pub fn raid_went(&self, login: &str) {
        let mut slot = self.state.end_stream.slot.lock().unwrap();
        if slot
            .run
            .as_mut()
            .is_some_and(|r| r.raid_went(login, now_ms()))
        {
            self.state.end_stream_announce(&mut slot);
            slot.wake.notify_one();
        }
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::post;
    axum::Router::new()
        .route(
            "/end-stream",
            axum::routing::get(
                |State(s): State<AppState>| async move { s.end_stream_get().map(Json) },
            )
            .post(|State(s): State<AppState>| async move { s.end_stream_start().map(Json) }),
        )
        .route(
            "/end-stream/skip",
            post(|State(s): State<AppState>| async move { s.end_stream_skip().map(Json) }),
        )
        .route(
            "/end-stream/cancel",
            post(|State(s): State<AppState>| async move { s.end_stream_cancel().map(Json) }),
        )
        .route(
            "/end-stream/raid",
            post(
                |State(s): State<AppState>, Json(p): Json<RaidParams>| async move {
                    s.end_stream_raid(p).map(Json)
                },
            ),
        )
        .route(
            "/end-stream/raid/skip",
            post(|State(s): State<AppState>| async move { s.end_stream_raid_skip().map(Json) }),
        )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::auth::Role;
    use crate::{Api, Controls, Live, Program, SwitchError, Transition};

    /// Outputs that go off air and stop recording when asked, and say what was asked.
    #[derive(Default)]
    struct FakeLive {
        live: Mutex<bool>,
        recording: Mutex<bool>,
        did: Arc<Mutex<Vec<String>>>,
    }

    impl Live for FakeLive {
        fn live_since(&self) -> Option<SystemTime> {
            self.live.lock().unwrap().then(SystemTime::now)
        }
        fn set_live(&self, live: bool, _end_broadcast: bool) -> Result<(), String> {
            self.did.lock().unwrap().push(format!("live {live}"));
            *self.live.lock().unwrap() = live;
            Ok(())
        }
        fn recording_since(&self) -> Option<SystemTime> {
            self.recording.lock().unwrap().then(SystemTime::now)
        }
        fn set_recording(&self, on: bool) -> Result<Option<String>, String> {
            self.did.lock().unwrap().push(format!("record {on}"));
            *self.recording.lock().unwrap() = on;
            Ok(None)
        }
    }

    struct FakeProgram {
        current: Mutex<String>,
        did: Arc<Mutex<Vec<String>>>,
    }

    impl Program for FakeProgram {
        fn scenes(&self) -> Vec<String> {
            vec!["live".into(), "ending".into(), "credits".into()]
        }
        fn current(&self) -> String {
            self.current.lock().unwrap().clone()
        }
        fn switch(&self, scene: &str, _t: Transition) -> Result<(), SwitchError> {
            if !self.scenes().iter().any(|s| s == scene) {
                return Err(SwitchError::UnknownScene(scene.into()));
            }
            self.did.lock().unwrap().push(format!("scene {scene}"));
            *self.current.lock().unwrap() = scene.into();
            Ok(())
        }
    }

    struct FakeRaid {
        fail: bool,
        did: Arc<Mutex<Vec<String>>>,
    }

    impl RaidPlatform for FakeRaid {
        fn raid(&self, login: &str) -> Result<(), String> {
            if self.fail {
                return Err("Twitch needs re-authorizing for raids".into());
            }
            self.did.lock().unwrap().push(format!("raid {login}"));
            Ok(())
        }
        fn cancel_raid(&self) -> Result<(), String> {
            self.did.lock().unwrap().push("cancel raid".into());
            Ok(())
        }
    }

    struct World {
        api: Api,
        did: Arc<Mutex<Vec<String>>>,
        live: Arc<FakeLive>,
        _dir: Dir,
    }

    /// A folder for the stream events (the credits cue needs them), gone with the test.
    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let d = std::env::temp_dir().join(format!(
                "cw-api-end-stream-{}-{}",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn world(steps: Option<&str>, raid_fails: Option<bool>) -> World {
        let did = Arc::new(Mutex::new(Vec::new()));
        let live = Arc::new(FakeLive {
            live: Mutex::new(true),
            recording: Mutex::new(true),
            did: did.clone(),
        });
        let config = steps.map(|s| {
            #[derive(Deserialize)]
            struct W {
                end_stream: EndStreamConfig,
            }
            toml::from_str::<W>(&format!("[end_stream]\nsteps = {s}"))
                .unwrap()
                .end_stream
        });
        let dir = Dir::new();
        let events = castwright_core::stream_events::Store::open(dir.0.join("events")).unwrap();
        let api = Api::new(
            Arc::new(|| json!({})),
            Controls {
                stream_events: Some(Arc::new(Mutex::new(events))),
                live: Some(live.clone()),
                program: Some(Arc::new(FakeProgram {
                    current: Mutex::new("live".into()),
                    did: did.clone(),
                })),
                end_stream: config,
                ..Default::default()
            },
        );
        if let Some(fail) = raid_fails {
            api.set_raid_platform(Arc::new(FakeRaid {
                fail,
                did: did.clone(),
            }));
        }
        World {
            api,
            did,
            live,
            _dir: dir,
        }
    }

    async fn rpc(api: &Api, method: &str, params: Value) -> Value {
        api.state
            .handle(
                &json!({"id": 1, "method": method, "params": params}).to_string(),
                true,
                &Role::admin(),
            )
            .await
    }

    /// Waits (up to 5 s) until the run's state says `want`.
    async fn until(w: &World, want: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..500 {
            let v = w.api.state.end_stream_get().unwrap();
            if want(&v["run"]) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never got there: {}", w.api.state.end_stream_get().unwrap());
    }

    fn did(w: &World) -> Vec<String> {
        w.did.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn without_config_end_stream_just_stops_the_outputs_and_recording() {
        let w = world(None, None);
        let r = rpc(&w.api, "end-stream.start", json!({})).await;
        assert_eq!(r["result"]["configured"], false, "{r}");
        until(&w, |r| r["state"] == "done").await;
        // Going off air in the fake doesn't stop its recording, so both are asked for.
        assert_eq!(did(&w), ["live false", "record false"]);
    }

    #[tokio::test]
    async fn the_full_sequence_runs_with_a_raid_target_from_the_booth() {
        let w = world(
            Some(
                r#"[{ scene = "ending", hold_s = 1 },
                    { scene = "credits", until = "credits-rest", max_s = 60 },
                    { raid = "ask" }, "stop-outputs", "stop-recording"]"#,
            ),
            Some(false),
        );
        let mut events = w.api.state.events.subscribe();
        let r = rpc(&w.api, "end-stream.start", json!({})).await;
        assert_eq!(r["result"]["run"]["state"], "running", "{r}");
        // A second start is refused while it runs.
        let again = rpc(&w.api, "end-stream.start", json!({})).await;
        assert_eq!(again["error"]["code"], 409, "{again}");

        // The credits wait for the page: report the cue's own `at_ms`.
        let v = until(&w, |r| r["waiting"] == "credits-rest").await;
        assert_eq!(v["run"]["step"], 1);
        let cue = loop {
            let e = events.recv().await.unwrap();
            if e.event == "credits" {
                break e.data["at_ms"].as_u64().unwrap();
            }
        };
        let stale = rpc(&w.api, "credits.rested", json!({"at_ms": cue - 1})).await;
        assert_eq!(stale["result"]["moved"], false);
        let rested = rpc(&w.api, "credits.rested", json!({"at_ms": cue})).await;
        assert_eq!(rested["result"]["moved"], true, "{rested}");

        until(&w, |r| r["waiting"] == "raid-target").await;
        let bad = rpc(&w.api, "end-stream.raid", json!({"target": "no such!"})).await;
        assert_eq!(bad["error"]["code"], 400, "{bad}");
        let ok = rpc(&w.api, "end-stream.raid", json!({"target": "@Pal"})).await;
        assert!(ok.get("error").is_none(), "{ok}");
        // Twitch took it and is counting down: still live until it says the raid went.
        let v = until(&w, |r| r["waiting"] == "raid-go").await;
        assert_eq!(v["run"]["steps"][2]["state"], "running");
        w.api.raid_went("someoneelse");
        assert!(*w.live.live.lock().unwrap(), "someone else's raid");
        assert_eq!(
            w.api.state.end_stream_get().unwrap()["run"]["waiting"],
            "raid-go"
        );
        w.api.raid_went("Pal");
        let v = until(&w, |r| r["state"] == "done").await;
        assert_eq!(
            did(&w),
            [
                "scene ending",
                "scene credits",
                "raid pal",
                "live false",
                "record false"
            ]
        );
        assert_eq!(v["run"]["steps"][2]["message"], "raided pal");
        // The event carried the run along the way.
        let mut saw_end = false;
        while let Ok(e) = events.try_recv() {
            if e.event == "end_stream" && e.data["run"]["state"] == "done" {
                saw_end = true;
            }
        }
        assert!(saw_end);
    }

    #[tokio::test]
    async fn cancelling_during_the_countdown_calls_the_raid_off_and_stays_live() {
        let w = world(Some(r#"[{ raid = "pal" }, "stop-outputs"]"#), Some(false));
        rpc(&w.api, "end-stream.start", json!({})).await;
        until(&w, |r| r["waiting"] == "raid-go").await;
        let r = rpc(&w.api, "end-stream.cancel", json!({})).await;
        assert_eq!(r["result"]["run"]["cancelling"], true, "{r}");
        let v = until(&w, |r| r["state"] == "cancelled").await;
        assert_eq!(v["run"]["steps"][0]["state"], "cancelled");
        assert_eq!(v["run"]["steps"][0]["message"], "the raid was called off");
        assert_eq!(did(&w), ["raid pal", "cancel raid"]);
        assert!(*w.live.live.lock().unwrap(), "still live");
    }

    #[tokio::test]
    async fn a_failed_raid_is_reported_and_the_stream_still_ends() {
        let w = world(Some(r#"[{ raid = "pal" }, "stop-outputs"]"#), Some(true));
        rpc(&w.api, "end-stream.start", json!({})).await;
        let v = until(&w, |r| r["state"] == "done").await;
        assert_eq!(v["run"]["steps"][0]["state"], "failed");
        assert!(
            v["run"]["steps"][0]["message"]
                .as_str()
                .unwrap()
                .contains("re-authorizing")
        );
        assert_eq!(did(&w), ["live false"]);
    }

    #[tokio::test]
    async fn no_raid_platform_fails_the_raid_step_only() {
        let w = world(Some(r#"[{ raid = "pal" }, "stop-outputs"]"#), None);
        rpc(&w.api, "end-stream.start", json!({})).await;
        let v = until(&w, |r| r["state"] == "done").await;
        assert!(
            v["run"]["steps"][0]["message"]
                .as_str()
                .unwrap()
                .contains("aren't available")
        );
        assert!(!*w.live.live.lock().unwrap());
    }

    #[tokio::test]
    async fn cancel_mid_hold_leaves_you_live() {
        let w = world(Some(r#"[{ hold_s = 600 }, "stop-outputs"]"#), None);
        rpc(&w.api, "end-stream.start", json!({})).await;
        until(&w, |r| r["waiting"] == "hold").await;
        let r = rpc(&w.api, "end-stream.cancel", json!({})).await;
        assert_eq!(r["result"]["run"]["state"], "cancelled", "{r}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(did(&w).is_empty());
        assert!(*w.live.live.lock().unwrap(), "still live");
        let again = rpc(&w.api, "end-stream.skip", json!({})).await;
        assert_eq!(again["error"]["code"], 409);
    }

    #[tokio::test]
    async fn skip_moves_past_a_long_hold() {
        let w = world(Some(r#"[{ hold_s = 600 }, "stop-outputs"]"#), None);
        rpc(&w.api, "end-stream.start", json!({})).await;
        until(&w, |r| r["waiting"] == "hold").await;
        rpc(&w.api, "end-stream.skip", json!({})).await;
        let v = until(&w, |r| r["state"] == "done").await;
        assert_eq!(v["run"]["steps"][0]["state"], "skipped");
        assert_eq!(did(&w), ["live false"]);
    }

    #[tokio::test]
    async fn an_unanswered_ask_times_out_and_skips_the_raid() {
        let w = world(
            Some(r#"[{ raid = "ask", timeout_s = 2 }, "stop-outputs"]"#),
            Some(false),
        );
        rpc(&w.api, "end-stream.start", json!({})).await;
        let v = until(&w, |r| r["state"] == "done").await;
        assert_eq!(v["run"]["steps"][0]["state"], "skipped");
        assert_eq!(did(&w), ["live false"]);
        // And a raid skip from the booth, the same.
        let w = world(Some(r#"[{ raid = "ask" }, "stop-outputs"]"#), Some(false));
        rpc(&w.api, "end-stream.start", json!({})).await;
        until(&w, |r| r["waiting"] == "raid-target").await;
        rpc(&w.api, "end-stream.raid-skip", json!({})).await;
        until(&w, |r| r["state"] == "done").await;
        assert_eq!(did(&w), ["live false"]);
    }

    #[tokio::test]
    async fn off_air_and_not_recording_has_nothing_to_end() {
        let w = world(None, None);
        *w.live.live.lock().unwrap() = false;
        *w.live.recording.lock().unwrap() = false;
        let r = rpc(&w.api, "end-stream.start", json!({})).await;
        assert_eq!(r["error"]["code"], 409, "{r}");
    }

    #[tokio::test]
    async fn the_state_lists_the_configured_steps_before_any_run() {
        let w = world(
            Some(r#"[{ scene = "ending", hold_s = 20 }, { raid = "pal", required = true }]"#),
            None,
        );
        let r = rpc(&w.api, "end-stream.get", json!({})).await;
        let v = &r["result"];
        assert_eq!(v["configured"], true);
        assert_eq!(v["run"], Value::Null);
        assert_eq!(
            v["steps"],
            json!([
                {"kind": "scene", "scene": "ending", "hold_s": 20, "required": false},
                {"kind": "raid", "raid": "pal", "required": true},
            ])
        );
    }

    #[tokio::test]
    async fn the_routes_and_methods_need_live_control() {
        assert_eq!(
            crate::scopes::method("end-stream.start"),
            Some("live:control")
        );
        assert_eq!(crate::scopes::method("credits.rested"), Some("events:read"));
        assert_eq!(crate::scopes::event("end_stream"), Some("live:control"));
        assert_eq!(
            crate::scopes::route("POST", "/end-stream/raid"),
            Some("live:control")
        );
    }
}

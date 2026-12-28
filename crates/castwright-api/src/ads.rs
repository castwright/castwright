// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch ad breaks over the API (#870): the break running now with its end, the next one
//! Twitch has scheduled, snoozes, and an optional break scene. The rules are in
//! [`castwright_core::ads`]; the engine reads Twitch ([`AdPlatforms`]), feeds breaks in from
//! EventSub ([`crate::Api::ad_break`]) and ticks the clock ([`crate::Api::ads_tick`]).
//!
//! ```text
//! ads.get                      GET /ads              ← <ads>
//! ads.snooze                   POST /ads/snooze      ← <ads>, after Twitch took the snooze
//!   409 off air, when Twitch refuses (no break coming, no snoozes left) or the sign-in lacks
//!   `channel:manage:ads` (then `scopes_ok` is false too); 404 without a Twitch sign-in;
//!   502 when Twitch can't be reached
//! event ads: <ads> on every change (not every second: count down from `break_ends_at`)
//!
//! <ads> = {"live": bool, "in_break": bool, "break_ends_at": ms | null,
//!          "break_length_s": n | null, "automatic": bool | null,
//!          "next_break_at": ms | null, "next_break_length_s": n | null,
//!          "snoozes_left": n | null, "next_snooze_at": ms | null,
//!          "preroll_free_s": n | null, "scopes_ok": bool, "message": string | null}
//!   ms: since the Unix epoch. Off air every schedule field is null.
//! ```
//!
//! The data channel gets `ads.in_break`, `ads.remaining_s` and `ads.next_in_s` (seconds,
//! `null` when nothing's scheduled) for a deck key or a data-bound overlay. They aren't on the
//! default on-air whitelist: they're for the streamer.

use std::sync::{Arc, Mutex, OnceLock};

use axum::http::StatusCode;
use castwright_core::ads::{
    AdBreak, AdError, AdSchedule, AdState, Ads, AdsConfig, Effect, Snoozed,
};
use serde_json::json;

use crate::{ApiError, AppState, Reply, SwitchRequest};

/// Reads Twitch's ad schedule and snoozes the next break. The engine implements it over
/// Helix; tests use a fake.
pub trait AdPlatforms: Send + Sync {
    /// Whether the sign-in has the ad scopes, as far as is known without asking Twitch:
    /// `Err` says what's missing. Never blocks.
    fn scopes(&self) -> Result<(), String> {
        Ok(())
    }
    /// Get Ad Schedule. Blocks.
    fn schedule(&self) -> Result<AdSchedule, AdError>;
    /// Snooze Next Ad. Blocks.
    fn snooze(&self) -> Result<Snoozed, AdError>;
}

/// The clock the ad state runs on, ms since the Unix epoch. Tests set their own.
pub(crate) type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Who the data channel says set the `ads.*` keys.
pub const BY: &str = "ads";

/// The ad state, what reads Twitch, and the clock.
pub(crate) struct AdsRun {
    machine: Mutex<Ads>,
    platforms: OnceLock<Arc<dyn AdPlatforms>>,
    clock: Mutex<Clock>,
    /// `[ads]` as the engine started, for an engine without an editable config.
    config: AdsConfig,
}

pub(crate) type SharedAds = Arc<AdsRun>;

impl AdsRun {
    pub(crate) fn new(config: AdsConfig) -> Self {
        Self {
            machine: Mutex::new(Ads::new()),
            platforms: OnceLock::new(),
            clock: Mutex::new(Arc::new(now_ms)),
            config,
        }
    }

    pub(crate) fn set_platforms(&self, p: Arc<dyn AdPlatforms>) {
        let _ = self.platforms.set(p);
    }

    #[cfg(test)]
    pub(crate) fn set_clock(&self, c: Clock) {
        *self.clock.lock().unwrap() = c;
    }

    fn now(&self) -> u64 {
        let c = self.clock.lock().unwrap().clone();
        c()
    }
}

impl AppState {
    /// `[ads]` as it stands: the editable config's, else what the engine started with.
    fn ads_config(&self) -> AdsConfig {
        match &self.editor {
            Some(e) => e.config().ads,
            None => self.ads.config.clone(),
        }
    }

    fn ads_state(&self) -> AdState {
        self.ads.machine.lock().unwrap().state().clone()
    }

    /// `ads.get` / `GET /ads`.
    pub(crate) fn ads_get(&self) -> Reply {
        Ok(json!(self.ads_state()))
    }

    /// Carries out what the state asked for, announces a change and keeps the data keys
    /// current. A schedule read runs in the background; its handle is returned for tests.
    fn ads_apply(
        &self,
        before: &AdState,
        effects: Vec<Effect>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut read = None;
        for e in effects {
            match e {
                Effect::Switch(scene) => {
                    let r = self.switch_as(
                        SwitchRequest {
                            scene: scene.clone(),
                            transition: None,
                            duration_ms: 0,
                        },
                        true,
                    );
                    if let Err(err) = r {
                        tracing::warn!(scene, "ads: couldn't switch program: {}", err.message);
                        self.ads.machine.lock().unwrap().switch_failed();
                    }
                }
                Effect::ReadSchedule => read = self.ads_read(),
            }
        }
        self.ads_announce(before);
        read
    }

    /// The `ads` event when the state changed, and the data keys either way (the countdown
    /// moves every second; a key set to what it holds tells no one).
    fn ads_announce(&self, before: &AdState) {
        let (state, remaining, next_in) = {
            let m = self.ads.machine.lock().unwrap();
            let now = self.ads.now();
            (m.state().clone(), m.remaining_s(now), m.next_in_s(now))
        };
        if &state != before {
            self.emit("ads", json!(state));
        }
        if let Some(data) = &self.data {
            for (key, value) in [
                ("ads.in_break", json!(state.in_break)),
                ("ads.remaining_s", json!(remaining)),
                ("ads.next_in_s", json!(next_in)),
            ] {
                if let Err(e) = data.set(key, value, BY) {
                    tracing::debug!(key, "ads: data key not set: {e}");
                }
            }
        }
    }

    /// Reads the schedule off the async workers and hands the answer to the state. Without
    /// platforms, or outside a runtime, the read fails at once (and is tried again later).
    fn ads_read(&self) -> Option<tokio::task::JoinHandle<()>> {
        let fail = |why: &str| {
            let now = self.ads.now();
            self.ads
                .machine
                .lock()
                .unwrap()
                .on_schedule(Err(AdError::Failed(why.into())), now);
        };
        let Some(p) = self.ads.platforms.get().cloned() else {
            fail("no Twitch sign-in to read the ad schedule with");
            return None;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            fail("the ad schedule can't be read here");
            return None;
        };
        let s = self.clone();
        Some(rt.spawn(async move {
            let r = tokio::task::spawn_blocking(move || p.schedule())
                .await
                .unwrap_or_else(|e| Err(AdError::Failed(format!("the Twitch call crashed: {e}"))));
            if let Err(e) = &r {
                tracing::debug!("ads: schedule not read: {}", e.message());
            }
            let before = s.ads_state();
            let now = s.ads.now();
            s.ads.machine.lock().unwrap().on_schedule(r, now);
            s.ads_announce(&before);
        }))
    }

    /// Once a second, from the engine: going live or off air, a break's end, the slow timer.
    pub(crate) fn ads_tick(&self) -> Option<tokio::task::JoinHandle<()>> {
        let live = self.is_live();
        let scene = self.program.as_ref().map(|p| p.current());
        let scopes = self.ads.platforms.get().map_or(Ok(()), |p| p.scopes());
        let now = self.ads.now();
        let (before, effects) = {
            let mut m = self.ads.machine.lock().unwrap();
            let before = m.state().clone();
            m.set_platform_scopes(scopes);
            let effects = m.tick(now, live, scene.as_deref());
            (before, effects)
        };
        self.ads_apply(&before, effects)
    }

    /// A break began (EventSub's `channel.ad_break.begin`).
    pub(crate) fn ad_break(&self, b: AdBreak) {
        let scene = self.program.as_ref().map(|p| p.current());
        let config = self.ads_config();
        let now = self.ads.now();
        let (before, effects) = {
            let mut m = self.ads.machine.lock().unwrap();
            let before = m.state().clone();
            // Live as of now, not as of the last tick.
            let mut effects = m.tick(now, self.is_live(), scene.as_deref());
            effects.extend(m.on_break(b, now, scene.as_deref(), config.break_scene.as_deref()));
            (before, effects)
        };
        self.ads_apply(&before, effects);
    }

    /// `ads.snooze` / `POST /ads/snooze`: pushes Twitch's next break back (5 minutes, Twitch's
    /// choice), then reads the schedule again.
    pub(crate) async fn ads_snooze(&self) -> Reply {
        let p = self.ads.platforms.get().cloned().ok_or_else(|| {
            ApiError::not_found("ad breaks need a Twitch sign-in, and this engine has none")
        })?;
        if !self.is_live() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "not live: Twitch only snoozes a live channel's next ad",
            ));
        }
        let r = tokio::task::spawn_blocking(move || p.snooze())
            .await
            .unwrap_or_else(|e| Err(AdError::Failed(format!("the Twitch call crashed: {e}"))));
        let before = self.ads_state();
        let now = self.ads.now();
        match r {
            Ok(s) => {
                self.ads.machine.lock().unwrap().on_snoozed(s, now);
                self.ads_announce(&before);
                // The rest of the schedule, read again before answering. A read already out
                // answers for the snooze too.
                if let Some(read) = self.ads_tick() {
                    let _ = read.await;
                }
                Ok(json!(self.ads_state()))
            }
            Err(AdError::MissingScope(m)) => {
                self.ads.machine.lock().unwrap().on_missing_scope(m.clone());
                self.ads_announce(&before);
                Err(ApiError::new(StatusCode::CONFLICT, m))
            }
            Err(AdError::Refused(m)) => Err(ApiError::new(StatusCode::CONFLICT, m)),
            Err(AdError::Failed(m)) => Err(ApiError::new(StatusCode::BAD_GATEWAY, m)),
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
            "/ads",
            get(|State(s): State<AppState>| async move { s.ads_get().map(Json) }),
        )
        .route(
            "/ads/snooze",
            post(|State(s): State<AppState>| async move { s.ads_snooze().await.map(Json) }),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;

    use axum::body::Body;
    use axum::http::Request;
    use castwright_core::data::DataStore;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::Role;
    use crate::scopes::Scopes;
    use crate::{Api, Controls, Live, Program, SwitchError, Transition};

    const T0: u64 = 1_800_000_000_000;

    struct FakeProgram(Mutex<String>);
    impl Program for FakeProgram {
        fn scenes(&self) -> Vec<String> {
            vec!["bench".into(), "overhead".into(), "brb".into()]
        }
        fn current(&self) -> String {
            self.0.lock().unwrap().clone()
        }
        fn switch(&self, scene: &str, _: Transition) -> Result<(), SwitchError> {
            if !self.scenes().iter().any(|s| s == scene) {
                return Err(SwitchError::UnknownScene(scene.into()));
            }
            *self.0.lock().unwrap() = scene.into();
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeLive(Mutex<bool>);
    impl Live for FakeLive {
        fn live_since(&self) -> Option<SystemTime> {
            self.0.lock().unwrap().then(SystemTime::now)
        }
        fn set_live(&self, live: bool, _: bool) -> Result<(), String> {
            *self.0.lock().unwrap() = live;
            Ok(())
        }
    }

    /// Twitch as the test wants it: what the schedule says, how a snooze goes, the scopes.
    struct FakeTwitch {
        next_at_ms: Mutex<Option<u64>>,
        snooze: Mutex<Result<Snoozed, AdError>>,
        scopes: Mutex<Result<(), String>>,
        reads: AtomicUsize,
        snoozes: AtomicUsize,
    }

    impl Default for FakeTwitch {
        fn default() -> Self {
            Self {
                next_at_ms: Mutex::new(Some(T0 + 600_000)),
                snooze: Mutex::new(Ok(Snoozed {
                    snoozes_left: 2,
                    next_snooze_at_ms: Some(T0 + 3_600_000),
                    next_at_ms: Some(T0 + 900_000),
                })),
                scopes: Mutex::new(Ok(())),
                reads: AtomicUsize::new(0),
                snoozes: AtomicUsize::new(0),
            }
        }
    }

    impl AdPlatforms for FakeTwitch {
        fn scopes(&self) -> Result<(), String> {
            self.scopes.lock().unwrap().clone()
        }
        fn schedule(&self) -> Result<AdSchedule, AdError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let next = *self.next_at_ms.lock().unwrap();
            Ok(AdSchedule {
                next_at_ms: next,
                next_length_s: next.map(|_| 90),
                snoozes_left: 3,
                next_snooze_at_ms: None,
                preroll_free_s: 0,
            })
        }
        fn snooze(&self) -> Result<Snoozed, AdError> {
            self.snoozes.fetch_add(1, Ordering::SeqCst);
            let r = self.snooze.lock().unwrap().clone();
            if let Ok(s) = &r {
                *self.next_at_ms.lock().unwrap() = s.next_at_ms;
            }
            r
        }
    }

    struct World {
        api: Api,
        program: Arc<FakeProgram>,
        live: Arc<FakeLive>,
        twitch: Arc<FakeTwitch>,
        data: Arc<DataStore>,
        clock: Arc<AtomicU64>,
    }

    impl World {
        fn new(break_scene: Option<&str>, platforms: bool) -> Self {
            let program = Arc::new(FakeProgram(Mutex::new("bench".into())));
            let live = Arc::new(FakeLive::default());
            let data = Arc::new(DataStore::default());
            let api = Api::new(
                Arc::new(|| json!({})),
                Controls {
                    program: Some(program.clone()),
                    live: Some(live.clone()),
                    data: Some(data.clone()),
                    ads_config: AdsConfig {
                        break_scene: break_scene.map(str::to_string),
                    },
                    ..Default::default()
                },
            );
            let clock = Arc::new(AtomicU64::new(T0));
            let c = clock.clone();
            api.state
                .ads
                .set_clock(Arc::new(move || c.load(Ordering::SeqCst)));
            let twitch = Arc::new(FakeTwitch::default());
            if platforms {
                api.set_ad_platforms(twitch.clone());
            }
            Self {
                api,
                program,
                live,
                twitch,
                data,
                clock,
            }
        }

        fn at(&self, ms: u64) {
            self.clock.store(ms, Ordering::SeqCst);
        }

        /// A tick, waiting out the schedule read it starts.
        async fn tick(&self) {
            if let Some(read) = self.api.state.ads_tick() {
                read.await.unwrap();
            }
        }

        async fn go_live(&self) {
            *self.live.0.lock().unwrap() = true;
            self.tick().await;
        }

        fn state(&self) -> Value {
            self.api.state.ads_get().unwrap()
        }

        fn key(&self, k: &str) -> Value {
            self.data.get(k).map(|e| e.value).unwrap_or(Value::Null)
        }

        fn ad_break(&self, start: u64, s: u32) {
            self.api.ad_break(AdBreak {
                started_at_ms: Some(start),
                duration_s: s,
                automatic: false,
            });
        }
    }

    async fn rpc(api: &Api, role: &Role, method: &str) -> Value {
        api.state
            .handle(
                &json!({"id": 1, "method": method, "params": {}}).to_string(),
                true,
                role,
            )
            .await
    }

    fn token(scopes: &[&str]) -> Role {
        Role::token(
            crate::tokens::Found {
                id: "booth".into(),
                hash: "h".into(),
                scopes: Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    fn ads_events(rx: &mut tokio::sync::broadcast::Receiver<crate::Event>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if e.event == "ads" {
                out.push(e.data);
            }
        }
        out
    }

    #[tokio::test]
    async fn a_break_counts_down_ends_and_the_schedule_is_read_again() {
        let w = World::new(None, true);
        let mut rx = w.api.state.events.subscribe();
        w.tick().await;
        assert_eq!(w.twitch.reads.load(Ordering::SeqCst), 0, "never off air");
        assert_eq!(w.state()["live"], false);

        w.go_live().await;
        assert_eq!(
            w.twitch.reads.load(Ordering::SeqCst),
            1,
            "read on going live"
        );
        let s = w.state();
        assert_eq!(s["next_break_at"], T0 + 600_000);
        assert_eq!(s["next_break_length_s"], 90);
        assert_eq!(s["snoozes_left"], 3);
        assert_eq!(s["scopes_ok"], true);
        assert_eq!(w.key("ads.next_in_s"), 600);
        assert_eq!(w.key("ads.in_break"), false);
        let seen = ads_events(&mut rx);
        assert_eq!(seen.last().unwrap(), &s, "every change is announced");

        // Twitch runs a break two minutes in, before the slow timer.
        w.at(T0 + 120_000);
        w.ad_break(T0 + 120_000, 90);
        let s = w.state();
        assert_eq!(s["in_break"], true);
        assert_eq!(s["break_ends_at"], T0 + 210_000);
        assert_eq!(s["break_length_s"], 90);
        assert_eq!(s["automatic"], false);
        assert_eq!(ads_events(&mut rx), vec![s.clone()]);
        assert_eq!(w.key("ads.in_break"), true);
        assert_eq!(w.key("ads.remaining_s"), 90);

        // The countdown moves the data keys, not the event.
        w.at(T0 + 170_000);
        w.tick().await;
        assert_eq!(w.key("ads.remaining_s"), 40);
        assert!(ads_events(&mut rx).is_empty(), "no event per second");

        // Over: the schedule is read again for the next one.
        *w.twitch.next_at_ms.lock().unwrap() = Some(T0 + 2_400_000);
        w.at(T0 + 210_000);
        w.tick().await;
        assert_eq!(w.twitch.reads.load(Ordering::SeqCst), 2);
        let s = w.state();
        assert_eq!(s["in_break"], false);
        assert_eq!(s["break_ends_at"], Value::Null);
        assert_eq!(s["next_break_at"], T0 + 2_400_000);
        assert_eq!(w.key("ads.in_break"), false);
        assert_eq!(w.key("ads.remaining_s"), 0);

        // The slow timer.
        w.at(T0 + 210_000 + castwright_core::ads::SCHEDULE_EVERY_MS);
        w.tick().await;
        assert_eq!(w.twitch.reads.load(Ordering::SeqCst), 3);

        // Off air: cleared, and no more reads.
        *w.live.0.lock().unwrap() = false;
        w.at(T0 + 99_000_000);
        w.tick().await;
        assert_eq!(w.twitch.reads.load(Ordering::SeqCst), 3);
        assert_eq!(w.state()["next_break_at"], Value::Null);
        assert_eq!(w.key("ads.next_in_s"), Value::Null);
    }

    #[tokio::test]
    async fn the_break_scene_goes_up_and_comes_back() {
        let w = World::new(Some("brb"), true);
        w.go_live().await;
        w.ad_break(T0, 60);
        assert_eq!(w.program.current(), "brb");
        w.at(T0 + 60_000);
        w.tick().await;
        assert_eq!(w.program.current(), "bench", "back to the scene before");
    }

    #[tokio::test]
    async fn a_scene_change_during_the_break_is_not_undone() {
        let w = World::new(Some("brb"), true);
        w.go_live().await;
        w.ad_break(T0, 60);
        assert_eq!(w.program.current(), "brb");
        w.api.switch_program("overhead").unwrap();
        w.at(T0 + 60_000);
        w.tick().await;
        assert_eq!(
            w.program.current(),
            "overhead",
            "the streamer's choice stands"
        );
        // Off air nothing switches.
        let off = World::new(Some("brb"), true);
        off.ad_break(T0, 60);
        assert_eq!(off.program.current(), "bench");
        assert_eq!(off.state()["in_break"], true, "but the break still shows");
    }

    #[tokio::test]
    async fn snoozing_pushes_the_break_back_and_reads_again() {
        let w = World::new(None, true);
        let admin = Role::admin();
        let r = rpc(&w.api, &admin, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 409, "off air: {r}");
        assert_eq!(w.twitch.snoozes.load(Ordering::SeqCst), 0);

        w.go_live().await;
        w.at(T0 + 1000);
        let r = rpc(&w.api, &admin, "ads.snooze").await;
        assert_eq!(r["result"]["next_break_at"], T0 + 900_000, "{r}");
        assert_eq!(r["result"]["snoozes_left"], 3, "the schedule read after it");
        assert_eq!(w.twitch.snoozes.load(Ordering::SeqCst), 1);
        assert_eq!(w.twitch.reads.load(Ordering::SeqCst), 2);

        *w.twitch.snooze.lock().unwrap() = Err(AdError::Refused("no snoozes left".into()));
        let r = rpc(&w.api, &admin, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 409, "{r}");
        assert_eq!(r["error"]["message"], "no snoozes left");
        assert_eq!(w.state()["scopes_ok"], true);

        *w.twitch.snooze.lock().unwrap() = Err(AdError::MissingScope(
            "sign in to Twitch again for ads".into(),
        ));
        let r = rpc(&w.api, &admin, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 409, "{r}");
        assert_eq!(w.state()["scopes_ok"], false);

        *w.twitch.snooze.lock().unwrap() = Err(AdError::Failed("timed out".into()));
        let r = rpc(&w.api, &admin, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 502, "{r}");

        let none = World::new(None, false);
        none.go_live().await;
        let r = rpc(&none.api, &admin, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 404, "{r}");
    }

    #[tokio::test]
    async fn a_sign_in_without_the_ad_scopes_says_so() {
        let w = World::new(None, true);
        *w.twitch.scopes.lock().unwrap() =
            Err("sign in to Twitch again: missing channel:read:ads".into());
        let mut rx = w.api.state.events.subscribe();
        w.tick().await;
        let s = w.state();
        assert_eq!(s["scopes_ok"], false);
        assert!(s["message"].as_str().unwrap().contains("channel:read:ads"));
        assert_eq!(ads_events(&mut rx), vec![s]);
        *w.twitch.scopes.lock().unwrap() = Ok(());
        w.tick().await;
        assert_eq!(w.state()["scopes_ok"], true);
        assert_eq!(w.state()["message"], Value::Null);
    }

    #[tokio::test]
    async fn state_read_reads_and_live_control_snoozes() {
        let w = World::new(None, true);
        w.go_live().await;
        let reader = token(&["state:read"]);
        let r = rpc(&w.api, &reader, "ads.get").await;
        assert_eq!(r["result"]["next_break_at"], T0 + 600_000, "{r}");
        let r = rpc(&w.api, &reader, "ads.snooze").await;
        assert_eq!(r["error"]["code"], 403, "{r}");
        let r = rpc(&w.api, &token(&["live:control"]), "ads.snooze").await;
        assert!(r["result"].is_object(), "{r}");

        let app = w.api.router();
        let r = app
            .clone()
            .oneshot(Request::get("/ads").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let b = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["live"], true);
        let r = app
            .oneshot(Request::post("/ads/snooze").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }

    #[tokio::test]
    async fn the_data_keys_stay_off_air() {
        let w = World::new(None, true);
        w.go_live().await;
        for k in ["ads.in_break", "ads.remaining_s", "ads.next_in_s"] {
            let e = w.data.get(k).unwrap_or_else(|| panic!("{k} set"));
            assert!(!e.on_air, "{k} is for the streamer");
            assert_eq!(w.data.on_air(k), None);
        }
    }
}

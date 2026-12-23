// SPDX-License-Identifier: AGPL-3.0-or-later
//! The treat queue over the API (castwright/booth#93). The states, pools and food run are in
//! [`castwright_core::treat_queue`].
//!
//! ```text
//! treats.queue.get                                GET /treats/queue
//! ← {"treats": [{"id": 1, "from": "Pat", "message": "enjoy", "state": "waiting",
//!                "item": {"app": "doordash", "restaurant": "…", "name": "…",
//!                         "price_cents": 900}, "added_ms": …, "changed_ms": …}],
//!    "pools": [{"app": "doordash", "restaurant": "…", "treats": [1], "total_cents": 900,
//!               "unpriced": 0, "order_at_cents": 1500, "ready": false, "reason": "short",
//!               "short_cents": 600}],
//!    "thresholds": [{"app": "doordash", "restaurant": "…", "order_at_cents": 1500}],
//!    "food_run_ms": 1797900000000, "now_ms": …}
//! treats.queue.add {from?, message?, item}        POST /treats/queue
//! treats.queue.mark {ids, state}                  POST /treats/queue/mark
//!    (`waiting`, `unfillable`, `ordered` or `tip`; all the ids or none)
//! treats.queue.swap {id, item}                    POST /treats/queue/swap
//! treats.queue.remove {id}                        DELETE /treats/queue/{id}
//! treats.queue.threshold {app, restaurant, order_at_cents}   POST /treats/queue/threshold
//! treats.queue.food-run {at_ms}                   POST /treats/queue/food-run
//!    (null clears either)
//! ← each answers with the queue as it is now, as `get` does
//! event treats.queue: the same, after any change
//! ```
//!
//! `reason` is `reached` or `food_run` for a ready pool, and `short` or `no_threshold` for one
//! that's waiting. Nothing is announced when a food run comes round: `food_run_ms` and
//! `now_ms` say how long until it's worth asking again.
//!
//! Admin only: the queue holds what viewers wrote. A treat added here sets off no alert and
//! counts toward no total.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use castwright_core::treat_queue::{Item, NewTreat, QueueError, State as TreatState, TreatQueue};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, AppState, Reply};

pub(crate) type SharedQueue = Arc<Mutex<TreatQueue>>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarkParams {
    pub ids: Vec<u64>,
    pub state: TreatState,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwapParams {
    pub id: u64,
    pub item: Item,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveParams {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThresholdParams {
    pub app: String,
    pub restaurant: String,
    pub order_at_cents: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FoodRunParams {
    pub at_ms: Option<u64>,
}

fn queue_error(e: QueueError) -> ApiError {
    let code = match e {
        QueueError::NotFound(_) => StatusCode::NOT_FOUND,
        QueueError::Invalid(_) => StatusCode::BAD_REQUEST,
        QueueError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    ApiError::new(code, e.to_string())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn view(q: &TreatQueue, now: u64) -> Value {
    json!({
        "treats": q.treats(),
        "pools": q.pools(now),
        "thresholds": q.thresholds(),
        "food_run_ms": q.food_run_ms(),
        "now_ms": now,
    })
}

impl AppState {
    fn treat_queue(&self) -> Result<&SharedQueue, ApiError> {
        self.treat_queue
            .as_ref()
            .ok_or_else(|| ApiError::not_found("this engine keeps no treat queue"))
    }

    /// Makes one change, and announces the queue as it is after it.
    fn treats_change<T>(
        &self,
        f: impl FnOnce(&mut TreatQueue, u64) -> Result<T, QueueError>,
    ) -> Reply {
        let mut q = self.treat_queue()?.lock().unwrap();
        let now = now_ms();
        f(&mut q, now).map_err(queue_error)?;
        let v = view(&q, now);
        // Still locked, so two changes are announced in the order they were made.
        self.emit("treats.queue", v.clone());
        Ok(v)
    }

    pub(crate) fn treats_queue_get(&self) -> Reply {
        Ok(view(&self.treat_queue()?.lock().unwrap(), now_ms()))
    }

    pub(crate) fn treats_queue_add(&self, p: NewTreat) -> Reply {
        self.treats_change(|q, now| q.add(p, now))
    }

    pub(crate) fn treats_queue_mark(&self, p: MarkParams) -> Reply {
        self.treats_change(|q, now| q.mark(&p.ids, p.state, now))
    }

    pub(crate) fn treats_queue_swap(&self, p: SwapParams) -> Reply {
        self.treats_change(|q, now| q.swap(p.id, p.item, now))
    }

    pub(crate) fn treats_queue_remove(&self, p: RemoveParams) -> Reply {
        self.treats_change(|q, _| q.remove(p.id))
    }

    pub(crate) fn treats_queue_threshold(&self, p: ThresholdParams) -> Reply {
        self.treats_change(|q, _| q.set_threshold(&p.app, &p.restaurant, p.order_at_cents))
    }

    pub(crate) fn treats_queue_food_run(&self, p: FoodRunParams) -> Reply {
        self.treats_change(|q, _| q.set_food_run(p.at_ms))
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::routing::{delete, get, post};
    type S = State<AppState>;
    axum::Router::new()
        .route(
            "/treats/queue",
            get(|State(s): S| async move { s.treats_queue_get().map(Json) }).post(
                |State(s): S, Json(p): Json<NewTreat>| async move {
                    s.treats_queue_add(p).map(Json)
                },
            ),
        )
        .route(
            "/treats/queue/mark",
            post(|State(s): S, Json(p): Json<MarkParams>| async move {
                s.treats_queue_mark(p).map(Json)
            }),
        )
        .route(
            "/treats/queue/swap",
            post(|State(s): S, Json(p): Json<SwapParams>| async move {
                s.treats_queue_swap(p).map(Json)
            }),
        )
        .route(
            "/treats/queue/threshold",
            post(|State(s): S, Json(p): Json<ThresholdParams>| async move {
                s.treats_queue_threshold(p).map(Json)
            }),
        )
        .route(
            "/treats/queue/food-run",
            post(|State(s): S, Json(p): Json<FoodRunParams>| async move {
                s.treats_queue_food_run(p).map(Json)
            }),
        )
        .route(
            "/treats/queue/{id}",
            delete(|State(s): S, Path(id): Path<u64>| async move {
                s.treats_queue_remove(RemoveParams { id }).map(Json)
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Api, Controls};

    fn add(price: u32) -> NewTreat {
        serde_json::from_value(json!({"from": "Pat", "item": {"app": "doordash",
            "restaurant": "Taco Spot", "name": "Burrito", "price_cents": price}}))
        .unwrap()
    }

    #[test]
    fn a_change_answers_with_the_queue_and_announces_it() {
        let api = Api::new(Arc::new(|| json!({})), Controls::default());
        assert_eq!(
            api.state.treats_queue_get().unwrap_err().code,
            StatusCode::NOT_FOUND
        );
        let s = api.with_treat_queue(TreatQueue::default()).state;
        let mut heard = s.events.subscribe();
        s.treats_queue_threshold(ThresholdParams {
            app: "doordash".into(),
            restaurant: "Taco Spot".into(),
            order_at_cents: Some(1500),
        })
        .unwrap();
        s.treats_queue_add(add(900)).unwrap();
        let v = s.treats_queue_add(add(700)).unwrap();
        assert_eq!(v["pools"][0]["reason"], "reached");
        assert_eq!(v["pools"][0]["treats"], json!([1, 2]));
        assert!(v["now_ms"].as_u64().unwrap() > 0);
        for _ in 0..3 {
            assert_eq!(heard.try_recv().unwrap().event, "treats.queue");
        }
        let mark = |ids: Vec<u64>| {
            s.treats_queue_mark(MarkParams {
                ids,
                state: TreatState::Ordered,
            })
        };
        assert_eq!(mark(vec![9]).unwrap_err().code, StatusCode::NOT_FOUND);
        assert!(heard.try_recv().is_err(), "a refusal announces nothing");
        let v = mark(vec![1, 2]).unwrap();
        assert_eq!(v["pools"], json!([]));
        assert_eq!(v["treats"][0]["state"], "ordered");
        assert_eq!(
            s.treats_queue_add(add(200_000)).unwrap_err().code,
            StatusCode::BAD_REQUEST
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! "Will it live?" over the API (#686): a prediction on the job on the bench, on Twitch and
//! YouTube at once, paid in viewer points. The rules (sides, limits, parimutuel payouts,
//! refunds, settling once) are in [`castwright_core::predictions`].
//!
//! ```text
//! predictions.get                        GET /predictions                 events:read
//! ← {"prediction": <p> | null, "recent": [<p>…], "available": bool,
//!    "limits": {"min_bet", "max_bet", "question"}}
//! predictions.open {question?}           POST /predictions                predictions:write
//! ← {"prediction": <p>}     on the job on the bench now, if any; 409 while one is going or
//!                           with points off; 400 for a question over 60 characters
//! predictions.close                      POST /predictions/close          predictions:write
//! ← {"prediction": <p>}     no more bets; 409 when none is open
//! predictions.resolve {outcome: "yes" | "no"}   POST /predictions/resolve   predictions:write
//! ← {"prediction": <p>}     pays out; 409 when none is going
//! predictions.cancel                     POST /predictions/cancel         predictions:write
//! ← {"prediction": <p>}     refunds every stake; 409 when none is going
//! event prediction: {"prediction": <p>} after any change: opened, a bet, closed, settled
//! hello: `predictions`, what predictions.get gives (`null` when they aren't set up), for
//!        `events:read` and the API token
//!
//! <p> = {"id", "question", "job_id"?, "device"?,
//!        "state": "open" | "closed" | "resolved" | "cancelled",
//!        "closed_ms"?, "settled_ms"?, "outcome"?: "yes" | "no", "settled_by"?,
//!        "totals": {"yes", "no"}, "bettors": {"yes", "no"}, "pot",
//!        "paid"?: [{"wallet": {"platform", "user_id"}, "name"?, "amount"}…]  (top 10)}
//! ```
//!
//! `predictions:write` (#686 follow-up) runs one and does nothing else, so a deck key can open,
//! lock and settle it without the API token; `admin` holds it too. The overlay page
//! (`/overlays/predictions`) reads `predictions.get` and follows the `prediction` event.
//!
//! Bets are `!bet yes <points>` / `!bet no <points>` in chat on either platform. The job on
//! the bench going `fixed` resolves its prediction `yes`, and `dead` resolves it `no`
//! ([`AppState::predictions_on_job`], fed from the `bench.job` event). Every point moved is
//! a ledger entry (`bet`, `payout`, `refund`). Opening, closing, settling are said in chat on
//! both platforms unless `[bench.prediction] announce = false`.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use castwright_core::bench::Job;
use castwright_core::chat::{ChatMessage, Platform};
use castwright_core::points::PointsError;
use castwright_core::predictions::{Changed, PredictionError, Predictions, Say, Side};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Role;
use crate::bench::now_ms;
use crate::{ApiError, AppState, Reply};

pub type SharedPredictions = Arc<Mutex<Predictions>>;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenParams {
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolveParams {
    pub outcome: Side,
}

fn prediction_error(e: PredictionError) -> ApiError {
    match e {
        PredictionError::Conflict(m) => ApiError::new(StatusCode::CONFLICT, m),
        PredictionError::Invalid(m) => ApiError::new(StatusCode::BAD_REQUEST, m),
        PredictionError::Points(PointsError::Insufficient { .. }) => {
            ApiError::new(StatusCode::CONFLICT, e.to_string())
        }
        PredictionError::Points(PointsError::Invalid(m)) => {
            ApiError::new(StatusCode::BAD_REQUEST, m)
        }
        other => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}

impl AppState {
    fn predictions(&self) -> Result<(&SharedPredictions, &crate::points::SharedPoints), ApiError> {
        match (&self.predictions, &self.points) {
            (Some(p), Some(pts)) => Ok((p, pts)),
            _ => Err(ApiError::not_found(
                "predictions aren't set up on this engine: they need viewer points",
            )),
        }
    }

    pub(crate) fn predictions_get(&self) -> Reply {
        let (preds, pts) = self.predictions()?;
        let available = pts.lock().unwrap().enabled();
        let preds = preds.lock().unwrap();
        let c = preds.config();
        Ok(json!({
            "prediction": preds.current().map(|p| p.json()),
            "recent": preds.recent().iter().map(|p| p.json()).collect::<Vec<_>>(),
            "available": available,
            "limits": {"min_bet": c.min_bet, "max_bet": c.max_bet, "question": c.question},
        }))
    }

    /// Tells everyone, and says what the change says to.
    fn prediction_changed(&self, c: Changed) -> Value {
        let v = json!({ "prediction": c.prediction.json() });
        self.emit("prediction", v.clone());
        for s in c.say {
            self.prediction_say(s);
        }
        v
    }

    fn prediction_say(&self, s: Say) {
        #[cfg(test)]
        self.predictions_said.lock().unwrap().push(s.clone());
        match s.platform {
            Some(p) => self.send_chat(p, s.text),
            None => {
                for p in Platform::ALL {
                    self.send_chat(p, s.text.clone());
                }
            }
        }
    }

    pub(crate) fn predictions_open(&self, p: OpenParams) -> Reply {
        let (preds, pts) = self.predictions()?;
        let job = self.data.as_deref().and_then(crate::bench::job);
        let c = {
            let pts = pts.lock().unwrap();
            preds
                .lock()
                .unwrap()
                .open(&pts, p.question, job.as_ref(), now_ms())
                .map_err(prediction_error)?
        };
        Ok(self.prediction_changed(c))
    }

    pub(crate) fn predictions_close(&self) -> Reply {
        let (preds, _) = self.predictions()?;
        let c = preds
            .lock()
            .unwrap()
            .close(now_ms())
            .map_err(prediction_error)?;
        Ok(self.prediction_changed(c))
    }

    pub(crate) fn predictions_resolve(&self, p: ResolveParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let (preds, pts) = self.predictions()?;
        let c = {
            let mut pts = pts.lock().unwrap();
            preds
                .lock()
                .unwrap()
                .resolve(&mut pts, p.outcome, &by, now_ms())
                .map_err(prediction_error)?
        };
        Ok(self.prediction_changed(c))
    }

    pub(crate) fn predictions_cancel(&self, role: &Role) -> Reply {
        let by = self.points_by(role);
        let (preds, pts) = self.predictions()?;
        let c = {
            let mut pts = pts.lock().unwrap();
            preds
                .lock()
                .unwrap()
                .cancel(&mut pts, &by, now_ms())
                .map_err(prediction_error)?
        };
        Ok(self.prediction_changed(c))
    }

    /// A chat message a chat plugin published: `!bet`.
    pub(crate) fn predictions_chat(&self, m: &ChatMessage) {
        let Ok((preds, pts)) = self.predictions() else {
            return;
        };
        let got = {
            let mut pts = pts.lock().unwrap();
            let mut preds = preds.lock().unwrap();
            preds
                .on_chat(&mut pts, m, now_ms())
                .map(|(say, changed)| (say, changed.then(|| preds.current().map(|p| p.json()))))
        };
        match got {
            Ok((say, changed)) => {
                if let Some(Some(p)) = changed {
                    self.emit("prediction", json!({ "prediction": p }));
                }
                if let Some(s) = say {
                    self.prediction_say(s);
                }
            }
            Err(e) => tracing::warn!("predictions: {e}"),
        }
    }

    /// The job on the bench changed: settles its prediction when it's fixed or dead.
    pub(crate) fn predictions_on_job(&self, job: Option<&Job>) {
        let Ok((preds, pts)) = self.predictions() else {
            return;
        };
        let got = {
            let mut pts = pts.lock().unwrap();
            preds.lock().unwrap().on_job(&mut pts, job, now_ms())
        };
        match got {
            Ok(Some(c)) => {
                self.prediction_changed(c);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("predictions: auto-resolve failed: {e}"),
        }
    }

    /// Follows the `bench.job` event to [`Self::predictions_on_job`], on the runtime there
    /// is. Without one (some tests), nothing auto-resolves.
    pub(crate) fn follow_job(&self) {
        if self.predictions.is_none() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut rx = self.events.subscribe();
        let s = self.clone();
        rt.spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match rx.recv().await {
                    Ok(e) if e.event == "bench.job" => {
                        let job: Option<Job> = s.data.as_deref().and_then(crate::bench::job);
                        s.predictions_on_job(job.as_ref());
                    }
                    Ok(_) => {}
                    // Missed some: look at the job as it is now.
                    Err(RecvError::Lagged(_)) => {
                        let job = s.data.as_deref().and_then(crate::bench::job);
                        s.predictions_on_job(job.as_ref());
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/predictions",
            get(|State(s): State<AppState>| async move { s.predictions_get().map(Json) }).post(
                |State(s): State<AppState>, Json(p): Json<OpenParams>| async move {
                    s.predictions_open(p).map(Json)
                },
            ),
        )
        .route(
            "/predictions/close",
            post(|State(s): State<AppState>| async move { s.predictions_close().map(Json) }),
        )
        .route(
            "/predictions/resolve",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<ResolveParams>| async move {
                    s.predictions_resolve(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/predictions/cancel",
            post(
                |State(s): State<AppState>, ext: axum::http::Extensions| async move {
                    s.predictions_cancel(&Role::of(&ext)).map(Json)
                },
            ),
        )
}

#[cfg(test)]
mod tests;

// SPDX-License-Identifier: AGPL-3.0-or-later
//! Viewer points over the API (#684). The rules (earning, the ledger, de-dupe, rollback) are in
//! [`castwright_core::points`]; this is where chat and stream events reach them, where chat
//! replies go out, and the calls.
//!
//! ```text
//! points.get {platform, user_id}           GET /points/balances/{platform}/{user_id}
//! ← <row>                                   points:read
//! points.balances {limit?}                  GET /points/balances?limit=
//! ← {"balances": [<row>…]}                  points:read; most points first
//! points.leaderboard {platform?, limit?}    GET /points/leaderboard?platform=&limit=
//! ← {"leaderboard": [<row>…], "name"}       events:read; wallets with points, top 10 by default;
//!                                           a linked pair is one row; `name` is the unit
//! points.spend {platform, user_id, amount, note?, ref?}       POST /points/spend
//! ← {"balance", "entry", "duplicate"?}      points:spend; 409 when short, `data: {balance}`
//! points.award {platform, user_id, amount, reason, ref?}      POST /points/award
//! ← {"balance", "entry", "duplicate"?}      points:award; 400 over `award_max`, 429 over
//!                                           `award_per_hour` (`data: {used, cap, left,
//!                                           retry_in_ms}`), 409 when points or awards are off
//! points.ledger {platform?, user_id?, since?, limit?}         GET /points/ledger
//! ← {"entries": [<entry>…]}                 admin; oldest first, the last 100 by default
//! points.rollback {id}                      POST /points/rollback
//! ← {"entries": [<entry>…]}                 admin; 409 when it was rolled back already
//! points.export                             GET /points/export
//! ← {"version": 1, "balances": [<row>…], "ledger": [<entry>…]}     admin
//! points.import <export>                    POST /points/import
//! ← {"mode": "replace" | "balances", "wallets", "entries", "backup"?}    admin
//! points.links                              GET /points/links
//! ← {"links": [{"home": <row>, "other": <row>, "group"}…]}             admin
//! points.link {a: <wallet>, b: <wallet>}    POST /points/link
//! ← {"entries": [<entry>…]}                 admin; 409 when either is linked already
//! points.unlink <wallet>                    POST /points/unlink
//! ← {"entries": [<entry>…]}                 admin; 409 when it isn't linked
//!
//! <wallet> = {"platform": "twitch" | "youtube", "user_id"}
//! <row> = {"platform", "user_id", "name"?, "login"?, "balance",
//!          "linked"?: {"platform", "user_id", "name"?}}
//! <entry> = {"id", "at_ms", "wallet": <wallet>, "delta", "balance", "reason",
//!            "by", "key"?, "note"?, "group"?, "undoes"?, "link"?: <wallet>}
//! ```
//!
//! A linked account (#684) reads and spends the shared wallet: `points.get` and
//! `points.spend` take either account's ids.
//!
//! A spend's or award's `by` is `plugin:<id>` for a plugin's token, `token:<id>` for another
//! token and `api` for the API token, and its `ref` is kept per `by`: a plugin retrying a spend
//! after a timeout sends the same `ref` and is charged once; an award, paid once. The award cap
//! is per `by` too.
//!
//! Chat: every `chat.message` a chat plugin publishes goes through [`AppState::points_chat`]
//! (activity for watch points, and the commands). A reply goes back out as the platform's chat
//! provider's own `chat.send` action, the same path `plugins.invoke` takes; nothing is sent
//! when that slot is `off`. Stream events reach [`AppState::points_event`] after the store
//! takes them, so a redelivery the store drops never gets this far, and one it can't see
//! (another session, a restart) is caught by the ledger's own keys.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use castwright_core::chat::{ChatMessage, Platform};
use castwright_core::points::{Export, Points, PointsError, Reply as Said, Wallet};
use castwright_core::stream_events::StreamEvent;
use serde::Deserialize;
use serde_json::json;

use crate::auth::Role;
use crate::{ApiError, AppState, Reply};

pub type SharedPoints = Arc<Mutex<Points>>;

/// The most rows or entries one call returns.
const MAX_LIMIT: usize = 10_000;
/// The biggest import, in bytes: a big ledger is a lot of JSON.
pub(crate) const MAX_IMPORT: usize = 256 * 1024 * 1024;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn points_error(e: PointsError) -> ApiError {
    match e {
        PointsError::Insufficient { balance } => {
            let mut err = ApiError::new(StatusCode::CONFLICT, e.to_string());
            err.data = Some(json!({ "balance": balance }));
            err
        }
        PointsError::Invalid(_) => ApiError::new(StatusCode::BAD_REQUEST, e.to_string()),
        PointsError::Off(_) => ApiError::new(StatusCode::CONFLICT, e.to_string()),
        PointsError::Cap {
            used,
            cap,
            left,
            retry_in_ms,
            ..
        } => {
            let mut err = ApiError::new(StatusCode::TOO_MANY_REQUESTS, e.to_string());
            err.data = Some(json!({
                "used": used, "cap": cap, "left": left, "retry_in_ms": retry_in_ms
            }));
            err
        }
        PointsError::NoEntry(_) => ApiError::not_found(e.to_string()),
        PointsError::AlreadyRolledBack(_) | PointsError::IsRollback(_) | PointsError::Link(_) => {
            ApiError::new(StatusCode::CONFLICT, e.to_string())
        }
        PointsError::Io { .. } => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WalletParams {
    pub platform: Platform,
    pub user_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitParams {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaderboardParams {
    #[serde(default)]
    pub platform: Option<Platform>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpendParams {
    pub platform: Platform,
    pub user_id: String,
    pub amount: u64,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AwardParams {
    pub platform: Platform,
    pub user_id: String,
    pub amount: u64,
    /// The plugin's words for it, kept as the entry's `note`.
    pub reason: String,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerParams {
    #[serde(default)]
    pub platform: Option<Platform>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub since: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RollbackParams {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkParams {
    pub a: WalletParams,
    pub b: WalletParams,
}

impl AppState {
    fn points(&self) -> Result<&SharedPoints, ApiError> {
        self.points
            .as_ref()
            .ok_or_else(|| ApiError::not_found("points aren't set up on this engine"))
    }

    /// Who a call is from, for the ledger's `by`.
    pub(crate) fn points_by(&self, role: &Role) -> String {
        match (self.plugin_of(role), role.owner()) {
            (Some(p), _) => format!("plugin:{p}"),
            (None, Some(t)) => format!("token:{t}"),
            (None, None) => "api".into(),
        }
    }

    pub(crate) fn points_get(&self, p: WalletParams) -> Reply {
        let points = self.points()?.lock().unwrap();
        let row = points.row(&Wallet::new(p.platform, p.user_id));
        Ok(serde_json::to_value(row).unwrap_or_default())
    }

    pub(crate) fn points_balances(&self, p: LimitParams) -> Reply {
        let points = self.points()?.lock().unwrap();
        let mut rows = points.balances();
        rows.truncate(p.limit.unwrap_or(1000).min(MAX_LIMIT));
        Ok(json!({ "balances": rows }))
    }

    pub(crate) fn points_leaderboard(&self, p: LeaderboardParams) -> Reply {
        let points = self.points()?.lock().unwrap();
        let rows = points.leaderboard(p.platform, p.limit.unwrap_or(10).min(MAX_LIMIT));
        Ok(json!({ "leaderboard": rows, "name": points.config().name }))
    }

    pub(crate) fn points_links(&self) -> Reply {
        let links = self.points()?.lock().unwrap().links();
        Ok(json!({ "links": links }))
    }

    pub(crate) fn points_link(&self, p: LinkParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let entries = self
            .points()?
            .lock()
            .unwrap()
            .link(
                &Wallet::new(p.a.platform, p.a.user_id),
                &Wallet::new(p.b.platform, p.b.user_id),
                &by,
                now_ms(),
            )
            .map_err(points_error)?;
        Ok(json!({ "entries": entries }))
    }

    pub(crate) fn points_unlink(&self, p: WalletParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let entries = self
            .points()?
            .lock()
            .unwrap()
            .unlink(&Wallet::new(p.platform, p.user_id), &by, now_ms())
            .map_err(points_error)?;
        Ok(json!({ "entries": entries }))
    }

    pub(crate) fn points_spend(&self, p: SpendParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let spent = self
            .points()?
            .lock()
            .unwrap()
            .spend(
                &Wallet::new(p.platform, p.user_id),
                p.amount,
                &by,
                p.note,
                p.reference.as_deref(),
                now_ms(),
            )
            .map_err(points_error)?;
        Ok(serde_json::to_value(spent).unwrap_or_default())
    }

    pub(crate) fn points_award(&self, p: AwardParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let awarded = self
            .points()?
            .lock()
            .unwrap()
            .award(
                &Wallet::new(p.platform, p.user_id),
                p.amount,
                &by,
                &p.reason,
                p.reference.as_deref(),
                now_ms(),
            )
            .map_err(points_error)?;
        Ok(serde_json::to_value(awarded).unwrap_or_default())
    }

    pub(crate) fn points_ledger(&self, p: LedgerParams) -> Reply {
        let wallet = match (p.platform, p.user_id) {
            (Some(platform), Some(id)) => Some(Wallet::new(platform, id)),
            (None, None) => None,
            _ => {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "give `platform` and `user_id` together",
                ));
            }
        };
        let points = self.points()?.lock().unwrap();
        let entries = points.ledger(
            wallet.as_ref(),
            p.since,
            p.limit.unwrap_or(100).min(MAX_LIMIT),
        );
        Ok(json!({ "entries": entries }))
    }

    pub(crate) fn points_rollback(&self, p: RollbackParams, role: &Role) -> Reply {
        let by = self.points_by(role);
        let entries = self
            .points()?
            .lock()
            .unwrap()
            .rollback(p.id, &by, now_ms())
            .map_err(points_error)?;
        Ok(json!({ "entries": entries }))
    }

    pub(crate) fn points_export(&self) -> Reply {
        let x = self.points()?.lock().unwrap().export();
        Ok(serde_json::to_value(x).unwrap_or_default())
    }

    pub(crate) fn points_import(&self, x: Export, role: &Role) -> Reply {
        let by = self.points_by(role);
        let r = self
            .points()?
            .lock()
            .unwrap()
            .import(x, &by, now_ms())
            .map_err(points_error)?;
        Ok(serde_json::to_value(r).unwrap_or_default())
    }

    /// A chat message a chat plugin published: activity, and maybe a command to answer.
    pub(crate) fn points_chat(&self, m: &ChatMessage) {
        let Some(points) = &self.points else {
            return;
        };
        let said = points.lock().unwrap().on_chat(m, now_ms());
        match said {
            Ok(replies) => {
                for r in replies {
                    self.points_say(r);
                }
            }
            Err(e) => tracing::warn!("points: {e}"),
        }
    }

    /// A stream event the store took: its bonus, once.
    pub(crate) fn points_event(&self, e: &StreamEvent) {
        let Some(points) = &self.points else {
            return;
        };
        if let Err(e) = points.lock().unwrap().on_event(e, now_ms()) {
            tracing::warn!("points: {e}");
        }
    }

    /// Pays a minute of watch points when one's due, while live.
    pub(crate) fn points_tick(&self) {
        let Some(points) = &self.points else {
            return;
        };
        // After a start mid-stream, who chatted lately comes back before the first minute.
        self.chatters_sync();
        let live = self.live.as_ref().is_some_and(|l| l.live_since().is_some());
        if let Err(e) = points.lock().unwrap().tick(now_ms(), live) {
            tracing::warn!("points: {e}");
        }
    }

    /// Sends a reply through the platform's chat provider, its `chat.send` action.
    fn points_say(&self, r: Said) {
        #[cfg(test)]
        self.points_said.lock().unwrap().push(r.clone());
        self.send_chat(r.platform, r.text);
    }

    /// Sends `text` to `platform`'s chat through its chat provider's `chat.send` action, the
    /// path `plugins.invoke` takes. Nothing is sent when that slot is `off` or the engine's.
    pub(crate) fn send_chat(&self, platform: Platform, text: String) {
        let plugin = self.with_providers(|p| p.get(platform.slot()).map(str::to_owned));
        let Some(plugin) = plugin.filter(|v| {
            v != castwright_core::plugins::OFF && v != castwright_core::plugins::ENGINE
        }) else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let s = self.clone();
        rt.spawn(async move {
            let params = json!({ "platform": platform.as_str(), "text": text });
            let call = crate::actions::InvokeParams {
                plugin: plugin.clone(),
                action: "chat.send".into(),
                params: Some(params),
            };
            if let Err(e) = s.plugins_invoke(call).await {
                tracing::warn!(plugin = %plugin, "a chat reply wasn't sent: {}", e.message);
            }
        });
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/points/balances",
            get(
                |State(s): State<AppState>, Query(p): Query<LimitParams>| async move {
                    s.points_balances(p).map(Json)
                },
            ),
        )
        .route(
            "/points/balances/{platform}/{user_id}",
            get(
                |State(s): State<AppState>,
                 Path((platform, user_id)): Path<(Platform, String)>| async move {
                    s.points_get(WalletParams { platform, user_id }).map(Json)
                },
            ),
        )
        .route(
            "/points/leaderboard",
            get(
                |State(s): State<AppState>, Query(p): Query<LeaderboardParams>| async move {
                    s.points_leaderboard(p).map(Json)
                },
            ),
        )
        .route(
            "/points/spend",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<SpendParams>| async move {
                    s.points_spend(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/points/award",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<AwardParams>| async move {
                    s.points_award(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/points/ledger",
            get(
                |State(s): State<AppState>, Query(p): Query<LedgerParams>| async move {
                    s.points_ledger(p).map(Json)
                },
            ),
        )
        .route(
            "/points/rollback",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<RollbackParams>| async move {
                    s.points_rollback(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/points/links",
            get(|State(s): State<AppState>| async move { s.points_links().map(Json) }),
        )
        .route(
            "/points/link",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<LinkParams>| async move {
                    s.points_link(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/points/unlink",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(p): Json<WalletParams>| async move {
                    s.points_unlink(p, &Role::of(&ext)).map(Json)
                },
            ),
        )
        .route(
            "/points/export",
            get(|State(s): State<AppState>| async move { s.points_export().map(Json) }),
        )
        .route(
            "/points/import",
            post(
                |State(s): State<AppState>,
                 ext: axum::http::Extensions,
                 Json(x): Json<Export>| async move {
                    s.points_import(x, &Role::of(&ext)).map(Json)
                },
            )
            .layer(axum::extract::DefaultBodyLimit::max(MAX_IMPORT)),
        )
}

#[cfg(test)]
mod tests;

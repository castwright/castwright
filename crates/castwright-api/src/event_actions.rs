// SPDX-License-Identifier: AGPL-3.0-or-later
//! Event rules (#683): a stream event fires an action a plugin offers. The rules are
//! `[[alerts.actions]]` ([`castwright_core::event_actions`]).
//!
//! - Each new stream event that would reach the alert box (test events included, quiet ones
//!   like an off-air Patreon pledge not) goes through every rule. A rule that matches sends
//!   its plugin `plugin.action` as `plugins.invoke` would, params checked against the action's
//!   schema, with one more field: `trigger` {rule, kind, platform, event_id?, test}. That's
//!   additive to plugin API v1, so a plugin that doesn't know it ignores it. The engine
//!   doesn't wait: the answer, an error, a plugin that's down or a rule naming a plugin or
//!   action that isn't there is a warning in the log, never more.
//! - `stream-events.actions` / `GET /stream-events/actions` (`admin`): the rules, each with
//!   `ready` and, when it isn't, `why`; and `plugins`, the running plugins' actions as
//!   `plugins.actions` lists them, for a rule editor.
//! - `stream-events.actions.set` / `PUT /stream-events/actions` (`admin`) {rules}: replace
//!   the rules, all of them, as the booth's rule editor saves them. Checked as the config is
//!   at load (a 400 lists every problem), then applied as a `set-event-actions` edit: saved
//!   to the config file, on the shared undo history, and live for the next event. Answers
//!   like `stream-events.actions`, plus the edit's `change` and `state`. `edit.apply` refuses
//!   that op, since `scenes:edit` isn't enough to fire plugin actions.
//! - `stream-events.actions.test` / `POST /stream-events/actions/test` (`admin`)
//!   {kind, platform?, user?, user_id?, user_login?, amount?, message?, gifted?, reward?,
//!   rule?}: a fake event through the rules, and only the rules: nothing is recorded, alerted
//!   or counted. `rule` fires just that one, even while it's `enabled = false`. Waits for each
//!   plugin's answer and returns `{event, fired: [{rule, plugin, action, params, result |
//!   error}]}`.

use axum::http::StatusCode;
use castwright_core::event_actions::ActionRule;
use castwright_core::stream_events::{Amount, Kind, Platform, Reward, StreamEvent, User};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Role;
use crate::stream_events::event_json;
use crate::{ApiError, AppState, Reply};

/// `stream-events.actions.test`'s parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestParams {
    kind: Kind,
    #[serde(default)]
    platform: Option<Platform>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_login: Option<String>,
    #[serde(default)]
    amount: Option<Amount>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    gifted: bool,
    #[serde(default)]
    reward: Option<Reward>,
    /// Fire only this rule, by name.
    #[serde(default)]
    rule: Option<String>,
}

/// `stream-events.actions.set`'s parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetParams {
    rules: Vec<ActionRule>,
}

/// What the plugin hears about why it was called.
fn trigger(rule: &str, e: &StreamEvent) -> Value {
    let mut t = json!({
        "rule": rule,
        "kind": castwright_core::alerts::kind_name(e.kind),
        "platform": serde_json::to_value(e.platform).unwrap_or_default(),
        "test": e.test,
    });
    if e.id != 0 {
        t["event_id"] = e.id.into();
    }
    t
}

impl AppState {
    fn rules(&self) -> Vec<ActionRule> {
        self.alerts.rules.read().unwrap().clone()
    }

    /// Runs a new event through the rules. Never waits, never fails: problems are logged.
    pub(crate) fn event_actions(&self, e: &StreamEvent) {
        for (i, r) in self.rules().iter().enumerate() {
            if !r.matches(e) {
                continue;
            }
            let name = r.name(i);
            let params = r.params_for(e);
            match self.action_send(&r.plugin, &r.action, params, Some(trigger(&name, e))) {
                Err(err) => tracing::warn!(
                    rule = %name, plugin = %r.plugin, action = %r.action, event = e.id,
                    "event rule didn't fire: {}", err.message
                ),
                Ok(call) => {
                    let Ok(rt) = tokio::runtime::Handle::try_current() else {
                        // Nobody to wait: the call went, its answer is dropped.
                        self.links.forget(&call.0);
                        continue;
                    };
                    let s = self.clone();
                    let (plugin, action) = (r.plugin.clone(), r.action.clone());
                    rt.spawn(async move {
                        match s.action_wait(&plugin, &action, call).await {
                            Ok(_) => tracing::debug!(rule = %name, plugin = %plugin, action = %action, "event rule fired"),
                            Err(err) => tracing::warn!(
                                rule = %name, plugin = %plugin, action = %action,
                                "event rule's action failed: {}", err.message
                            ),
                        }
                    });
                }
            }
        }
    }

    /// Why rule `r` can't fire right now, if it can't.
    fn rule_blocked(&self, r: &ActionRule) -> Option<String> {
        let known = self
            .plugins
            .as_ref()
            .is_some_and(|reg| reg.lock().unwrap().get(&r.plugin).is_some());
        if !known {
            return Some(format!("no plugin `{}` is installed", r.plugin));
        }
        let Some(c) = self.links.connected(&r.plugin) else {
            return Some(format!("`{}` isn't running", r.plugin));
        };
        if !c.actions.iter().any(|a| a.id == r.action) {
            return Some(format!(
                "`{}` doesn't offer `{}` right now",
                r.plugin, r.action
            ));
        }
        None
    }

    /// `stream-events.actions`: the rules and whether each can fire, and what plugins offer.
    pub(crate) fn event_actions_list(&self) -> Reply {
        let rules: Vec<Value> = self
            .rules()
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let mut v = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
                v["id"] = r.name(i).into();
                v["enabled"] = r.enabled.into();
                let why = self.rule_blocked(r);
                v["ready"] = why.is_none().into();
                if let Some(why) = why {
                    v["why"] = why.into();
                }
                v
            })
            .collect();
        let plugins = self.plugins_actions()?["plugins"].take();
        Ok(json!({ "rules": rules, "plugins": plugins }))
    }

    /// `stream-events.actions.set`: replace the rules, checked as loading checks them.
    pub(crate) async fn event_actions_set(&self, p: SetParams) -> Reply {
        let problems = castwright_core::event_actions::problems(&p.rules);
        if !problems.is_empty() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, problems.join("; ")));
        }
        let done = self
            .edit(crate::Edit::Apply(Box::new(
                castwright_core::edit::Op::SetEventActions { rules: p.rules },
            )))
            .await?;
        let mut out = self.event_actions_list()?;
        out["change"] = done["change"].clone();
        out["state"] = done["state"].clone();
        Ok(out)
    }

    /// `stream-events.actions.test`: a fake event through the rules alone.
    pub(crate) async fn event_actions_test(&self, p: TestParams) -> Reply {
        let e = StreamEvent {
            id: 0,
            platform_id: None,
            at: castwright_core::stream_events::rfc3339(crate::stream_events::now_ms() / 1000),
            platform: p.platform.unwrap_or(Platform::External),
            kind: p.kind,
            user: User {
                id: p.user_id,
                login: p.user_login,
                display: p.user.unwrap_or_else(|| "Test viewer".into()),
                anonymous: false,
            },
            amount: p
                .amount
                .or_else(|| crate::stream_events::test_amount(p.kind)),
            usd_cents: None,
            message: p.message,
            gifter_total: None,
            gifted: p.gifted,
            gift_platform_id: None,
            gift_of: None,
            reward: p.reward,
            test: true,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
        };
        e.validate()
            .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
        let mut picked: Vec<(String, ActionRule)> = Vec::new();
        for (i, r) in self.rules().iter().enumerate() {
            let name = r.name(i);
            match &p.rule {
                Some(want) if *want != name => continue,
                Some(_) => {
                    // Named: tried even while it's off.
                    let mut r = r.clone();
                    r.enabled = true;
                    picked.push((name, r));
                }
                None => picked.push((name, r.clone())),
            }
        }
        if let Some(want) = &p.rule
            && picked.is_empty()
        {
            return Err(ApiError::not_found(format!("no event rule `{want}`")));
        }
        let calls = picked
            .into_iter()
            .filter(|(_, r)| r.matches(&e))
            .map(|(name, r)| {
                let params = r.params_for(&e);
                let sent = self.action_send(
                    &r.plugin,
                    &r.action,
                    params.clone(),
                    Some(trigger(&name, &e)),
                );
                async move {
                    let answer = match sent {
                        Ok(call) => self.action_wait(&r.plugin, &r.action, call).await,
                        Err(err) => Err(err),
                    };
                    let mut v = json!({
                        "rule": name, "plugin": r.plugin, "action": r.action, "params": params,
                    });
                    match answer {
                        Ok(mut a) => v["result"] = a["result"].take(),
                        Err(err) => {
                            v["error"] =
                                json!({ "code": err.code.as_u16(), "message": err.message })
                        }
                    }
                    v
                }
            });
        let fired = futures_util::future::join_all(calls).await;
        Ok(json!({ "event": event_json(&e, &Role::admin()), "fired": fired }))
    }
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/stream-events/actions",
            get(|State(s): State<AppState>| async move { s.event_actions_list().map(Json) }).put(
                |State(s): State<AppState>, Json(p): Json<SetParams>| async move {
                    s.event_actions_set(p).await.map(Json)
                },
            ),
        )
        .route(
            "/stream-events/actions/test",
            post(
                |State(s): State<AppState>, Json(p): Json<TestParams>| async move {
                    s.event_actions_test(p).await.map(Json)
                },
            ),
        )
}

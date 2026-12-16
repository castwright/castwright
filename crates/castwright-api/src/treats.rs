// SPDX-License-Identifier: AGPL-3.0-or-later
//! The treat menu over the API (#442): what viewers can send as a delivery-app gift card.
//!
//! ```text
//! treats.menu.get               GET /treats/menu
//! ← {"menu": {"title": "Treats for IamMrCupp", "inbox": "treats@…",
//!             "apps": [{"app": "doordash", "gift_card_url": "https://…"}],
//!             "items": [{"id": "iced-latte", "app": "doordash", "restaurant": "…",
//!                        "name": "…", "price_cents": 1250,
//!                        "image": {"type": "image/png", "data": "<base64>"}}]}}
//!    (`menu` is null until one is set)
//! treats.menu.set {menu}        POST /treats/menu   {"menu": {…}}
//! ← {"menu": {…}}
//! event treats.menu: {"menu": {…}} after a change
//! ```
//!
//! The booth's menu editor (castwright/booth#93) is the only writer. The engine keeps the
//! menu in a file and hands it to the castwright-relay client, which sends it to the relay
//! for the public `/treats` page. The relay checks it fully and its verdict shows in the
//! relay status (`menu`, `menu_error`); here only the outline is checked. Admin only: the
//! menu holds the treats inbox address.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{ApiError, AppState, Reply};

/// The largest menu taken, pictures included (the relay's limit too).
pub const MAX_MENU_BYTES: usize = 16 * 1024 * 1024;

/// The treat menu, kept in a file, with a watch for the relay client.
#[derive(Clone)]
pub struct TreatMenu {
    path: Option<Arc<PathBuf>>,
    tx: Arc<watch::Sender<Option<Value>>>,
}

impl TreatMenu {
    /// Reads the menu from `path` (none yet is fine; a damaged file is set aside as
    /// `<path>.bad`). Returns a warning to log, if any.
    pub fn open(path: PathBuf) -> (Self, Option<String>) {
        let (menu, warning) = match std::fs::read(&path) {
            Ok(b) => match serde_json::from_slice::<Value>(&b) {
                Ok(v) if outline(&v).is_ok() => (Some(v), None),
                _ => {
                    let bad = path.with_extension("json.bad");
                    let _ = std::fs::rename(&path, &bad);
                    (
                        None,
                        Some(format!(
                            "the treat menu in {} was damaged; set aside as {}",
                            path.display(),
                            bad.display()
                        )),
                    )
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
            Err(e) => (
                None,
                Some(format!(
                    "couldn't read the treat menu {}: {e}",
                    path.display()
                )),
            ),
        };
        let menu = Self {
            path: Some(Arc::new(path)),
            tx: Arc::new(watch::channel(menu).0),
        };
        (menu, warning)
    }

    /// A menu kept in memory only, for tests.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            tx: Arc::new(watch::channel(None).0),
        }
    }

    /// The menu as it is now.
    pub fn get(&self) -> Option<Value> {
        self.tx.borrow().clone()
    }

    /// Hears every change, starting with the menu as it is.
    pub fn subscribe(&self) -> watch::Receiver<Option<Value>> {
        self.tx.subscribe()
    }

    fn set(&self, menu: Value) -> Result<(), ApiError> {
        outline(&menu).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let bytes = serde_json::to_vec(&menu)
                .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            std::fs::write(&tmp, bytes)
                .and_then(|_| std::fs::rename(&tmp, path.as_ref()))
                .map_err(|e| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("couldn't save the treat menu: {e}"),
                    )
                })?;
        }
        self.tx.send_replace(Some(menu));
        Ok(())
    }
}

/// The outline every menu needs: an object with `title`, `inbox`, `apps` and `items`, under
/// the size limit. The relay checks the rest.
fn outline(menu: &Value) -> Result<(), String> {
    let o = menu.as_object().ok_or("the menu isn't an object")?;
    for (k, ok) in [
        ("title", o.get("title").is_some_and(Value::is_string)),
        ("inbox", o.get("inbox").is_some_and(Value::is_string)),
        ("apps", o.get("apps").is_some_and(Value::is_array)),
        ("items", o.get("items").is_some_and(Value::is_array)),
    ] {
        if !ok {
            return Err(format!("the menu needs `{k}`"));
        }
    }
    let size = serde_json::to_vec(menu).map_or(usize::MAX, |b| b.len());
    if size > MAX_MENU_BYTES {
        return Err(format!(
            "the menu is over {} MiB; use smaller pictures",
            MAX_MENU_BYTES / 1024 / 1024
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetParams {
    pub menu: Value,
}

impl AppState {
    fn treat_menu(&self) -> Result<&TreatMenu, ApiError> {
        self.treats
            .as_ref()
            .ok_or_else(|| ApiError::not_found("this engine keeps no treat menu"))
    }

    /// `treats.menu.get` / `GET /treats/menu`.
    pub(crate) fn treats_menu_get(&self) -> Reply {
        Ok(json!({ "menu": self.treat_menu()?.get() }))
    }

    /// `treats.menu.set` / `POST /treats/menu`.
    pub(crate) fn treats_menu_set(&self, p: SetParams) -> Reply {
        self.treat_menu()?.set(p.menu.clone())?;
        let data = json!({ "menu": p.menu });
        self.emit("treats.menu", data.clone());
        Ok(data)
    }
}

/// The HTTP routes, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{DefaultBodyLimit, State};
    use axum::routing::get;
    axum::Router::new().route(
        "/treats/menu",
        get(|State(s): State<AppState>| async move { s.treats_menu_get().map(Json) })
            .post(
                |State(s): State<AppState>, Json(p): Json<SetParams>| async move {
                    s.treats_menu_set(p).map(Json)
                },
            )
            .layer(DefaultBodyLimit::max(MAX_MENU_BYTES + 1024)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu() -> Value {
        json!({"title": "Treats", "inbox": "treats@example.com",
               "apps": [{"app": "doordash", "gift_card_url": "https://example.com/g"}],
               "items": []})
    }

    #[test]
    fn a_menu_is_kept_heard_and_survives_a_restart() {
        let d = std::env::temp_dir().join(format!("cw-api-treats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let path = d.join("treats-menu.json");
        let (m, warning) = TreatMenu::open(path.clone());
        assert!(warning.is_none() && m.get().is_none());
        let mut rx = m.subscribe();
        m.set(menu()).unwrap();
        assert!(rx.has_changed().unwrap());
        assert_eq!(rx.borrow_and_update().clone(), Some(menu()));
        let (again, _) = TreatMenu::open(path.clone());
        assert_eq!(again.get(), Some(menu()));
        // A bad one is refused and the old one stays.
        let e = m.set(json!({"title": "x"})).unwrap_err();
        assert_eq!(e.code, StatusCode::BAD_REQUEST);
        assert_eq!(m.get(), Some(menu()));
        std::fs::write(&path, "{nope").unwrap();
        let (damaged, warning) = TreatMenu::open(path.clone());
        assert!(damaged.get().is_none() && warning.unwrap().contains("damaged"));
        let _ = std::fs::remove_dir_all(&d);
    }
}

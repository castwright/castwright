// SPDX-License-Identifier: AGPL-3.0-or-later
//! A camera's controls on its source (castwright/castwright#439): exposure, white balance,
//! focus, zoom and whatever else the device offers ([`castwright_core::device_controls`]).
//!
//! ```text
//! GET  /sources/{id}/controls                       the device's controls, values now, what's saved
//! POST /sources/{id}/controls {"values": {"zoom_absolute": 120}, "save": true}
//! ```
//!
//! A POST sets the values on the camera right away; nothing restarts. With `save` (the
//! default) it's also an edit: saved on the source, undoable, and applied again each time
//! the camera starts. `"save": false` is for a slider being dragged: the camera follows, and
//! the release saves. Buttons (`pan_tilt_reset`) act once and are never saved.
//!
//! Every value must name one of the camera's controls and be a value it takes, or nothing
//! is set (400). Values the camera can't take right now, like a manual exposure while
//! exposure is automatic, come back in `skipped` with the reason.
//!
//! After each POST, `source.controls` goes to every client: `{"source", "controls",
//! "skipped"}`, so another desk's sliders follow.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use castwright_core::device_controls::{self, Applied, Control};
use castwright_core::model::{Id, Source};
use serde::Deserialize;

use crate::{ApiError, AppState, Edit, Reply};

/// What the engine offers: the device behind a source, read and set. Both block on the
/// device, so the routes run them off the async threads.
pub trait DeviceControls: Send + Sync {
    /// The controls of `source`'s device, with their values now.
    fn list(&self, source: &Source) -> Result<Vec<Control>, String>;
    /// Sets `values` on `source`'s device. They've been checked against [`Self::list`].
    fn set(&self, source: &Source, values: &BTreeMap<String, i64>) -> Result<Applied, String>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetParams {
    values: BTreeMap<String, i64>,
    #[serde(default = "yes")]
    save: bool,
}

fn yes() -> bool {
    true
}

impl AppState {
    fn device_controls(&self) -> Result<std::sync::Arc<dyn DeviceControls>, ApiError> {
        self.device_controls
            .get()
            .cloned()
            .ok_or_else(|| ApiError::not_found("this engine doesn't drive camera controls"))
    }

    /// The source as the config has it, if it's a kind with controls.
    fn controlled_source(&self, id: &str) -> Result<Source, ApiError> {
        let config = self.editor()?.config();
        let source = config
            .source(&Id::new(id))
            .ok_or_else(|| ApiError::not_found(format!("no source `{id}`")))?;
        if source.kind.controls().is_none() {
            return Err(ApiError::not_found(format!(
                "source `{id}` has no camera controls"
            )));
        }
        Ok(source.clone())
    }

    async fn get_controls(&self, id: String) -> Reply {
        let source = self.controlled_source(&id)?;
        let d = self.device_controls()?;
        let saved = source.kind.controls().cloned().unwrap_or_default();
        let controls = blocking(move || d.list(&source).map_err(conflict)).await?;
        Ok(serde_json::json!({ "source": id, "controls": controls, "saved": saved }))
    }

    async fn set_controls(&self, id: String, p: SetParams) -> Reply {
        let source = self.controlled_source(&id)?;
        let d = self.device_controls()?;
        let on_device = source.clone();
        let values = p.values.clone();
        let applied = blocking(move || {
            let now = d.list(&on_device).map_err(conflict)?;
            device_controls::check(&now, &values)
                .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e))?;
            d.set(&on_device, &values).map_err(conflict)
        })
        .await?;
        let mut saved = source.kind.controls().cloned().unwrap_or_default();
        let mut edit = serde_json::Value::Null;
        if p.save {
            let mut next = source.clone();
            if let castwright_core::model::SourceKind::V4l2 { controls, .. } = &mut next.kind {
                controls.extend(device_controls::savable(&applied.controls, &p.values));
                saved = controls.clone();
            }
            if next != source {
                edit = self
                    .edit(Edit::Apply(Box::new(
                        castwright_core::edit::Op::SetSource { source: next },
                    )))
                    .await?;
            }
        }
        let event = serde_json::json!({
            "source": id,
            "controls": applied.controls,
            "skipped": applied.skipped,
        });
        self.emit("source.controls", event.clone());
        let mut reply = event;
        reply["saved"] = serde_json::json!(saved);
        reply["edit"] = edit;
        Ok(reply)
    }
}

/// The device couldn't be read or set (unplugged, busy, no `v4l2-ctl`): a 409.
fn conflict(e: String) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, e)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route(
        "/sources/{id}/controls",
        get(
            |State(s): State<AppState>, Path(id): Path<String>| async move {
                s.get_controls(id).await.map(Json)
            },
        )
        .post(
            |State(s): State<AppState>, Path(id): Path<String>, Json(p): Json<SetParams>| async move {
                s.set_controls(id, p).await.map(Json)
            },
        ),
    )
}

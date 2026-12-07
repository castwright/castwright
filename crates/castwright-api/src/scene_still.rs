// SPDX-License-Identifier: AGPL-3.0-or-later
//! A small still of any scene, on program or not (castwright/castwright#284): thumbnails for
//! the desk's scene list and its OBS import dialog.
//!
//! ```text
//! GET /scenes/{id}/still?width=320&format=jpeg&quality=80
//! ← 200 image/jpeg (or image/png), Cache-Control: no-store,
//!   X-Castwright-Still-Size: 320x180
//!   X-Castwright-Still-Sources: cam=live,pixy=placeholder,clock=blank
//!
//! scene.still {scene, width?, format?, quality?}
//! ← {"scene": "overhead", "format": "jpeg", "mime": "image/jpeg", "width": 320, "height": 180,
//!    "image": "<base64>",
//!    "sources": [{"id": "cam", "shown": "live"}, {"id": "pixy", "shown": "placeholder"}]}
//! ```
//!
//! `width` defaults to 320 and is capped at 640 (16 at the least); the height follows the
//! canvas. `format` is `jpeg` (the default; `jpg` works too) or `png`; `quality` (JPEG, 1–100)
//! defaults to 80.
//!
//! A still is drawn apart from the program (its own small GPU device, on a worker thread), so
//! the program never waits for it. It never starts a source: a running source gives the frame
//! it has, and one that isn't running shows its layer's fallback (`placeholder`) or nothing
//! (`blank`). Hidden items are left out, as on program.
//!
//! Stills are drawn one at a time. A request that waits more than 10 s for its turn gets a 503;
//! ask for the scenes one after another rather than all at once.
//!
//! The full token only: the overlay token gets a 403.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use serde_json::json;

use crate::{ApiError, AppState, SceneStill, ScreenshotError, Shot, ShotFormat};

/// The widest still: the engine's renderer caps it the same way.
pub const MAX_WIDTH: u32 = 640;
const DEFAULT_WIDTH: u32 = 320;
/// How long a request waits for the still before it.
const QUEUE_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StillQuery {
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StillParams {
    scene: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u8>,
}

fn shot(q: &StillQuery) -> Result<Shot, ApiError> {
    let format = match q.format.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("jpeg" | "jpg") => ShotFormat::Jpeg,
        Some("png") => ShotFormat::Png,
        Some(other) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("format `{other}` isn't supported: use jpeg or png"),
            ));
        }
    };
    Ok(Shot {
        format,
        width: Some(q.width.unwrap_or(DEFAULT_WIDTH).clamp(16, MAX_WIDTH)),
        height: None,
        quality: (format == ShotFormat::Jpeg).then(|| q.quality.unwrap_or(80).clamp(1, 100)),
    })
}

fn mime(f: ShotFormat) -> &'static str {
    match f {
        ShotFormat::Png => "image/png",
        ShotFormat::Jpeg => "image/jpeg",
    }
}

impl AppState {
    /// Draw `scene`'s still, waiting for any still before it.
    pub(crate) async fn scene_still(
        &self,
        scene: &str,
        q: &StillQuery,
    ) -> Result<(Shot, SceneStill), ApiError> {
        let shot = shot(q)?;
        let Some(shots) = self.screenshots.clone() else {
            return Err(ApiError::not_found("scene stills aren't available"));
        };
        let _turn = tokio::time::timeout(QUEUE_WAIT, self.stills.clone().acquire_owned())
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "busy drawing other stills: try again shortly",
                )
            })?
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let id = scene.to_string();
        let still = tokio::task::spawn_blocking(move || shots.scene_still(&id, shot))
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| match e {
                ScreenshotError::NoSuchSource => ApiError::not_found(format!("no scene `{scene}`")),
                ScreenshotError::Failed(why) => {
                    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why)
                }
            })?;
        Ok((shot, still))
    }

    /// `scene.still`.
    pub(crate) async fn scene_still_json(&self, p: StillParams) -> crate::Reply {
        let q = StillQuery {
            width: p.width,
            format: p.format,
            quality: p.quality,
        };
        let (shot, still) = self.scene_still(&p.scene, &q).await?;
        Ok(json!({
            "scene": p.scene,
            "format": match shot.format { ShotFormat::Png => "png", ShotFormat::Jpeg => "jpeg" },
            "mime": mime(shot.format),
            "width": still.width,
            "height": still.height,
            "image": B64.encode(&still.image),
            "sources": still.sources.iter()
                .map(|(id, shown)| json!({"id": id, "shown": shown}))
                .collect::<Vec<_>>(),
        }))
    }
}

async fn still_image(
    State(s): State<AppState>,
    Path(scene): Path<String>,
    Query(q): Query<StillQuery>,
) -> Result<Response, ApiError> {
    let (shot, still) = s.scene_still(&scene, &q).await?;
    let sources = still
        .sources
        .iter()
        .map(|(id, shown)| format!("{id}={shown}"))
        .collect::<Vec<_>>()
        .join(",");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime(shot.format))
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            "X-Castwright-Still-Size",
            format!("{}x{}", still.width, still.height),
        )
        .header("X-Castwright-Still-Sources", sources)
        .body(axum::body::Body::from(still.image))
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// The HTTP route, merged into the native router.
pub(crate) fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/scenes/{id}/still", axum::routing::get(still_image))
}

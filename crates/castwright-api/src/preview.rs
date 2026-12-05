// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GET /preview`: a low-rate MJPEG stream of the program, or of one source, for the desk's
//! preview panel (§2.14). Each frame is a [`Screenshots`] JPEG, so it costs the sources nothing
//! and the compositor only the scale and encode. An `<img src="/preview?token=…">` plays it.
//!
//! Query: `source` (default the program), `fps` (default 10, 0.5–30), `width` (default 640,
//! 64–1920; height follows the aspect ratio), `quality` (JPEG, 1–100, default 70).

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use serde::Deserialize;

use crate::{ApiError, AppState, PROGRAM, ScreenshotError, Screenshots, Shot, ShotFormat};

const BOUNDARY: &str = "cwframe";

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PreviewQuery {
    source: Option<String>,
    fps: Option<f64>,
    width: Option<u32>,
    quality: Option<u8>,
}

/// One multipart part: headers, the JPEG, and the line break before the next boundary.
fn part(jpeg: &[u8]) -> Bytes {
    let head = format!(
        "--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    );
    let mut out = Vec::with_capacity(head.len() + jpeg.len() + 2);
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(jpeg);
    out.extend_from_slice(b"\r\n");
    Bytes::from(out)
}

async fn shoot(
    shots: &Arc<dyn Screenshots>,
    source: &str,
    shot: Shot,
) -> Result<Vec<u8>, ScreenshotError> {
    let (shots, source) = (shots.clone(), source.to_string());
    tokio::task::spawn_blocking(move || shots.screenshot(&source, shot))
        .await
        .unwrap_or_else(|e| Err(ScreenshotError::Failed(e.to_string())))
}

pub(crate) async fn preview(
    State(s): State<AppState>,
    Query(q): Query<PreviewQuery>,
) -> Result<Response, ApiError> {
    let Some(shots) = s.screenshots.clone() else {
        return Err(ApiError::not_found("previews aren't available"));
    };
    let source = q.source.unwrap_or_else(|| PROGRAM.to_string());
    let fps = q
        .fps
        .filter(|f| f.is_finite())
        .unwrap_or(10.0)
        .clamp(0.5, 30.0);
    let shot = Shot {
        format: ShotFormat::Jpeg,
        width: Some(q.width.unwrap_or(640).clamp(64, 1920)),
        height: None,
        quality: Some(q.quality.unwrap_or(70).clamp(1, 100)),
    };
    // The first frame decides the status: an unknown source is a 404, not an empty stream.
    let first = match shoot(&shots, &source, shot).await {
        Ok(jpeg) => Some(jpeg),
        Err(ScreenshotError::NoSuchSource) => {
            return Err(ApiError::not_found(format!("no video source {source:?}")));
        }
        Err(ScreenshotError::Failed(_)) => None, // not started yet: the stream waits for it
    };
    let period = Duration::from_secs_f64(1.0 / fps);
    let stream = futures_util::stream::unfold(
        (first, tokio::time::interval(period)),
        move |(mut pending, mut tick)| {
            let (shots, source) = (shots.clone(), source.clone());
            async move {
                loop {
                    tick.tick().await;
                    let jpeg = match pending.take() {
                        Some(jpeg) => jpeg,
                        // A frame that fails (a source restarting) is skipped, not the end.
                        None => match shoot(&shots, &source, shot).await {
                            Ok(jpeg) => jpeg,
                            Err(_) => continue,
                        },
                    };
                    return Some((Ok::<_, std::convert::Infallible>(part(&jpeg)), (None, tick)));
                }
            }
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/x-mixed-replace; boundary={BOUNDARY}"),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Controls, router_with};
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    /// Program frames are "P<n>"; source `cam` fails its first two shots; others don't exist.
    #[derive(Default)]
    struct FakeShots {
        calls: Mutex<u32>,
        last: Mutex<Option<Shot>>,
    }

    impl Screenshots for FakeShots {
        fn screenshot(&self, source: &str, shot: Shot) -> Result<Vec<u8>, ScreenshotError> {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            *self.last.lock().unwrap() = Some(shot);
            match source {
                PROGRAM => Ok(format!("P{n}").into_bytes()),
                "cam" if *n <= 2 => Err(ScreenshotError::Failed("starting".into())),
                "cam" => Ok(b"C".to_vec()),
                _ => Err(ScreenshotError::NoSuchSource),
            }
        }
    }

    fn app(shots: Arc<FakeShots>) -> axum::Router {
        router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                screenshots: Some(shots),
                ..Default::default()
            },
        )
    }

    /// Reads the body until `parts` frames have arrived, and returns their payloads.
    async fn frames(res: Response, parts: usize) -> Vec<Vec<u8>> {
        let mut body = res.into_body();
        let mut buf = Vec::new();
        let mut out = Vec::new();
        while out.len() < parts {
            let chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
            buf.extend_from_slice(&chunk);
            while let Some(start) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..start]).to_string();
                assert!(head.starts_with("--cwframe\r\nContent-Type: image/jpeg"));
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let body_at = start + 4;
                if buf.len() < body_at + len + 2 {
                    break;
                }
                out.push(buf[body_at..body_at + len].to_vec());
                buf.drain(..body_at + len + 2);
            }
        }
        out
    }

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    #[tokio::test]
    async fn streams_program_frames_as_multipart_jpeg() {
        let shots = Arc::new(FakeShots::default());
        let res = app(shots.clone())
            .oneshot(
                Request::get("/preview?fps=30&width=320&quality=50")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "multipart/x-mixed-replace; boundary=cwframe"
        );
        let got = frames(res, 3).await;
        assert_eq!(got, [b"P1".to_vec(), b"P2".to_vec(), b"P3".to_vec()]);
        let shot = shots.last.lock().unwrap().unwrap();
        assert_eq!(shot.format, ShotFormat::Jpeg);
        assert_eq!(
            (shot.width, shot.height, shot.quality),
            (Some(320), None, Some(50))
        );
    }

    #[tokio::test]
    async fn limits_size_and_quality() {
        let shots = Arc::new(FakeShots::default());
        let res = app(shots.clone())
            .oneshot(
                Request::get("/preview?width=99999&quality=0&fps=500")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        frames(res, 1).await;
        let shot = shots.last.lock().unwrap().unwrap();
        assert_eq!((shot.width, shot.quality), (Some(1920), Some(1)));
    }

    #[tokio::test]
    async fn unknown_source_is_404_and_a_starting_one_waits() {
        let shots = Arc::new(FakeShots::default());
        let res = app(shots.clone())
            .oneshot(
                Request::get("/preview?source=nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let shots = Arc::new(FakeShots::default());
        let res = app(shots)
            .oneshot(
                Request::get("/preview?source=cam&fps=30")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(frames(res, 1).await, [b"C".to_vec()]);
    }

    #[tokio::test]
    async fn without_screenshots_there_is_no_preview() {
        let res = crate::router()
            .oneshot(Request::get("/preview").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}

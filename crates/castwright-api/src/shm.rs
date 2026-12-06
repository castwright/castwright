// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program in shared memory, for a desk on the same machine as the engine
//! (castwright/castwright#201). Remote clients use `GET /preview` (MJPEG) instead.
//!
//! # Asking for it
//!
//! Over HTTP (with the API token, as every route):
//!
//! ```text
//! POST /program/shm   {"width": 1280, "height": 720, "fps": 30}
//! ← 200 {"path": "/dev/shm/castwright-4242-program-1280x720.cwbf",
//!        "width": 1280, "height": 720, "fps": 30.0, "lease_ms": 10000}
//! DELETE /program/shm  → 200 {"released": true}
//! ```
//!
//! Or over the WebSocket: `program.shm` {width?, height?, fps?} with the same result, and
//! `program.shm.release`.
//!
//! Every field is optional (send `{}` over HTTP). A missing width is the canvas's, capped at
//! 1280; a missing height follows the canvas's aspect ratio; a missing fps is the canvas's.
//! Sizes are capped at the canvas and rounded down to even; fps is 0.5 up to the canvas's.
//! Use the size and rate in the reply, not the ones you asked for.
//!
//! Only a client connected over loopback (127.0.0.1 or ::1) may ask: anyone else gets 403.
//! With no program compositor running, it's 404.
//!
//! # The lease
//!
//! The reply is a lease for `lease_ms` (10 s). Ask again with the same request every 2–3 s to
//! renew it; each ask returns the same path while the size is the same. When the lease lapses
//! (or after `release`), the engine stops writing and deletes the file. There's one stream at a
//! time: asking for another size replaces it, under a new path, and deletes the old file.
//!
//! The engine creates the file on its next frame after the lease starts, so it may not exist
//! for a few milliseconds after the reply: retry opening it for up to a second.
//!
//! # The file
//!
//! All integers little-endian. A 64-byte header, then two frame slots of `width × height × 4`
//! bytes each, BGRA (B first), rows packed with no padding, top row first, opaque (A = 255):
//!
//! | offset | type | field |
//! |---|---|---|
//! | 0 | u32 | magic, the bytes `CWBF` (0x46425743) |
//! | 4 | u32 | version, 1 |
//! | 8 | u32 | width |
//! | 12 | u32 | height |
//! | 16 | u64 | `seq`: frames published so far, 0 = none yet |
//! | 24 | u64 | heartbeat: Unix time in ms the writer last touched the file |
//! | 32 | — | reserved, zero, up to 64 |
//! | 64 | bytes | slot 0 |
//! | 64 + w·h·4 | bytes | slot 1 |
//!
//! Frame `seq` is in slot `seq % 2`. The writer fills the other slot, then stores the new
//! `seq` (a release store), so reading is a seqlock:
//!
//! 1. `s = seq`. If 0, there's no frame yet.
//! 2. Copy slot `s % 2` (or draw from it directly).
//! 3. Read `seq` again. If it's more than `s + 1`, the writer has started on the slot you
//!    copied: throw the copy away and start over. Otherwise the copy is frame `s`.
//!
//! A reader that only redraws when `seq` changes, and never holds a slot across a writer
//! tick, keeps up at any rate the engine allows. A slow reader can't stall the engine: the
//! writer never waits, it only skips frames.
//!
//! The heartbeat moves at least twice a second while the engine is writing. If it's more than
//! about 2 s old, the engine has stopped (or the lease lapsed): show the program as offline and
//! ask for a new lease. If the file is gone, likewise.
//!
//! In Python, with `mmap`:
//!
//! ```text
//! import mmap, struct, time
//! f = open(lease["path"], "rb")
//! m = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
//! magic, ver, w, h = struct.unpack_from("<4sIII", m, 0)
//! assert magic == b"CWBF" and ver == 1
//! size = w * h * 4
//! def frame(last):
//!     s = struct.unpack_from("<Q", m, 16)[0]
//!     if s == 0 or s == last: return None, last
//!     at = 64 + (s % 2) * size
//!     data = m[at:at + size]
//!     if struct.unpack_from("<Q", m, 16)[0] > s + 1: return None, last  # torn: retry
//!     return data, s
//! alive = time.time() * 1000 - struct.unpack_from("<Q", m, 24)[0] < 2000
//! ```

use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::StatusCode;
use serde::Deserialize;

use crate::{ApiError, AppState, Reply};

/// What a client asks for; see the module docs.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ShmRequest {
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
}

/// Whether the request came over loopback. Without the peer's address (a server not run with
/// connect info), it didn't.
pub(crate) fn local(ext: &axum::http::Extensions) -> bool {
    ext.get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|c| c.0.ip().is_loopback())
}

impl AppState {
    fn shm(&self, local: bool) -> Result<&castwright_core::program_shm::ProgramShm, ApiError> {
        if !local {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "the program in shared memory is for clients on this machine; use /preview",
            ));
        }
        self.program_shm
            .as_deref()
            .ok_or_else(|| ApiError::not_found("no program running"))
    }

    pub(crate) fn shm_lease(&self, local: bool, req: ShmRequest) -> Reply {
        let lease = self.shm(local)?.lease(req.width, req.height, req.fps);
        Ok(serde_json::to_value(lease).unwrap_or_default())
    }

    pub(crate) fn shm_release(&self, local: bool) -> Reply {
        self.shm(local)?.release();
        Ok(serde_json::json!({ "released": true }))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use castwright_core::program_shm::ProgramShm;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::{Controls, router_with};

    fn app(shm: Option<Arc<ProgramShm>>) -> axum::Router {
        router_with(
            Arc::new(|| serde_json::json!({})),
            Controls {
                program_shm: shm,
                ..Default::default()
            },
        )
    }

    fn req(method: &str, from: Option<&str>, body: &str) -> Request<Body> {
        let mut r = Request::builder()
            .method(method)
            .uri("/program/shm")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        if let Some(from) = from {
            r.extensions_mut()
                .insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
        }
        r
    }

    async fn json(res: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn a_local_client_gets_a_lease() {
        let shm = Arc::new(ProgramShm::new(std::env::temp_dir(), 1920, 1080, 30));
        let res = app(Some(shm.clone()))
            .oneshot(req(
                "POST",
                Some("127.0.0.1:5555"),
                r#"{"width": 1280, "fps": 30}"#,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = json(res).await;
        assert_eq!(
            (v["width"].as_u64(), v["height"].as_u64()),
            (Some(1280), Some(720))
        );
        assert_eq!(v["fps"], 30.0);
        assert_eq!(v["lease_ms"], 10_000);
        assert!(
            v["path"]
                .as_str()
                .unwrap()
                .ends_with("-program-1280x720.cwbf")
        );
        assert!(shm.current(std::time::Instant::now()).is_some());

        let res = app(Some(shm.clone()))
            .oneshot(req("DELETE", Some("[::1]:5555"), ""))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(shm.current(std::time::Instant::now()).is_none());
    }

    #[tokio::test]
    async fn remote_and_unknown_peers_are_refused() {
        let shm = Arc::new(ProgramShm::new(std::env::temp_dir(), 1920, 1080, 30));
        for from in [Some("192.168.1.20:5555"), None] {
            let res = app(Some(shm.clone()))
                .oneshot(req("POST", from, "{}"))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{from:?}");
        }
        assert!(shm.current(std::time::Instant::now()).is_none());
    }

    #[tokio::test]
    async fn without_a_program_it_is_404() {
        let res = app(None)
            .oneshot(req("POST", Some("127.0.0.1:1"), "{}"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}

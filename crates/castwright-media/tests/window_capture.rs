// SPDX-License-Identifier: AGPL-3.0-or-later
//! Window capture through the real portal, resumed from a saved restore token so no picker
//! appears. The token file is read, and the new single-use token written back:
//!
//! ```sh
//! CW_TEST_WINDOW_TOKEN_FILE=~/castwright-spikes/r13.token cargo test -p castwright-media --features gst --test window_capture
//! ```
#![cfg(feature = "gst")]

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::MediaCaps;
use castwright_media::window_capture::{TokenStore, WindowCaptureUnit};

/// A store backed by the token file, so the test leaves a valid token behind.
struct FileStore(std::path::PathBuf);
impl TokenStore for FileStore {
    fn load(&self, _: &str) -> Option<String> {
        std::fs::read_to_string(&self.0)
            .ok()
            .map(|t| t.trim().to_string())
    }
    fn save(&self, _: &str, token: &str) {
        std::fs::write(&self.0, token).unwrap();
    }
}

#[test]
fn restored_window_capture_delivers_frames_without_a_prompt() {
    let Ok(file) = std::env::var("CW_TEST_WINDOW_TOKEN_FILE") else {
        eprintln!("skipping: set CW_TEST_WINDOW_TOKEN_FILE to a file holding a restore token");
        return;
    };
    let store = Arc::new(FileStore(file.into()));
    let before = store.load("w");
    let mut u = WindowCaptureUnit::new("w", store.clone(), MediaCaps::detect())
        .pick_timeout(Duration::from_secs(10));
    let t0 = Instant::now();
    u.start().unwrap();
    let h = loop {
        let h = u.health();
        if matches!(h, UnitHealth::Live { fps: Some(_) } | UnitHealth::Failed(_))
            || t0.elapsed() > Duration::from_secs(15)
        {
            break h;
        }
        sleep(Duration::from_millis(200));
    };
    eprintln!("after {:.1}s: {h:?}", t0.elapsed().as_secs_f32());
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
    // KDE hands back the same token on restore; other portals issue a new one. Either way a
    // usable token must be left in the store.
    let after = store.load("w");
    eprintln!(
        "token {}",
        if after == before {
            "unchanged (KDE reuses it)"
        } else {
            "replaced"
        }
    );
    assert!(
        after.is_some_and(|t| !t.is_empty()),
        "a restore token is saved"
    );
    u.stop();
}

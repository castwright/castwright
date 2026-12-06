// SPDX-License-Identifier: AGPL-3.0-or-later
//! The browser unit and helper lifecycle against a fake helper that speaks the same protocol.
//! The fake is this test binary re-run with `CW_FAKE_BROWSER_HELPER=1`, so no CEF is needed.

use std::io::BufRead;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameWriter;
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::browser::{BrowserHost, BrowserUnit};

/// Run as the fake helper: on `open`, write a 30 fps test pattern into the frame file.
#[test]
fn fake_helper_entry() {
    if std::env::var("CW_FAKE_BROWSER_HELPER").is_err() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str(&line) {
                let _ = tx.send(v);
            }
        }
    });
    let mut views: Vec<(String, FrameWriter, u32, u32)> = vec![];
    let mut frame = 0u8;
    loop {
        loop {
            match rx.try_recv() {
                Ok(cmd) if cmd["op"] == "open" => {
                    let (w, h) = (
                        cmd["width"].as_u64().unwrap() as u32,
                        cmd["height"].as_u64().unwrap() as u32,
                    );
                    let path = std::path::PathBuf::from(cmd["shm"].as_str().unwrap());
                    views.push((
                        cmd["id"].as_str().unwrap().into(),
                        FrameWriter::create(&path, w, h).unwrap(),
                        w,
                        h,
                    ));
                }
                Ok(cmd) if cmd["op"] == "close" => {
                    views.retain(|v| v.0 != cmd["id"].as_str().unwrap())
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => std::process::exit(0),
            }
        }
        frame = frame.wrapping_add(1);
        for (_, w, width, height) in &mut views {
            let buf = vec![frame; (*width * *height * 4) as usize];
            w.write(&buf, *width, *height, *width as usize * 4);
        }
        sleep(Duration::from_millis(33));
    }
}

fn host() -> Arc<BrowserHost> {
    Arc::new(
        BrowserHost::new(std::env::current_exe().unwrap()).with_args(
            [
                "fake_helper_entry",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from),
            [("CW_FAKE_BROWSER_HELPER".to_string(), "1".to_string())],
        ),
    )
}

fn settle(u: &mut dyn Unit, secs: u64, want: impl Fn(&UnitHealth) -> bool) -> UnitHealth {
    let t0 = Instant::now();
    loop {
        let h = u.health();
        if want(&h) || t0.elapsed() > Duration::from_secs(secs) {
            return h;
        }
        sleep(Duration::from_millis(100));
    }
}

#[test]
fn views_share_one_helper_and_go_live() {
    let host = host();
    let mut a = BrowserUnit::new(
        "meter",
        "http://127.0.0.1:8780/panel/meter",
        64,
        32,
        30,
        host.clone(),
    );
    let mut b = BrowserUnit::new(
        "alerts",
        "https://example.invalid/",
        64,
        32,
        30,
        host.clone(),
    );
    a.start().unwrap();
    let pid = host.pid();
    b.start().unwrap();
    assert_eq!(host.pid(), pid, "the second view reuses the running helper");
    for u in [&mut a, &mut b] {
        let h = settle(u, 10, |h| matches!(h, UnitHealth::Live { fps: Some(_) }));
        let UnitHealth::Live { fps: Some(f) } = h else {
            panic!("{h:?}")
        };
        assert!((20.0..=35.0).contains(&f), "fps {f}");
    }
}

#[test]
fn a_helper_crash_fails_every_view_and_a_restart_respawns_it() {
    let host = host();
    let mut a = BrowserUnit::new(
        "chat",
        "http://127.0.0.1:3131/overlay",
        32,
        32,
        30,
        host.clone(),
    );
    a.start().unwrap();
    assert!(matches!(
        settle(&mut a, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));

    let pid = host.pid().unwrap();
    #[cfg(unix)]
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    #[cfg(windows)]
    std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .status()
        .unwrap();
    let h = settle(&mut a, 5, |h| matches!(h, UnitHealth::Failed(_)));
    assert_eq!(h, UnitHealth::Failed("browser helper exited".into()));

    // What the supervisor does next: stop, then start again.
    a.stop();
    a.start().unwrap();
    assert_ne!(host.pid(), Some(pid), "a new helper process");
    assert!(matches!(
        settle(&mut a, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
}

#[test]
fn a_missing_helper_fails_to_start() {
    let host = Arc::new(BrowserHost::new("/nonexistent/castwright-browser"));
    let mut u = BrowserUnit::new("x", "about:blank", 8, 8, 30, host);
    assert!(
        u.start()
            .unwrap_err()
            .contains("can't start the browser helper")
    );
}

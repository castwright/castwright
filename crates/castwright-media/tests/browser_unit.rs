// SPDX-License-Identifier: AGPL-3.0-or-later
//! The browser unit and helper lifecycle against a fake helper that speaks the same protocol.
//! The fake is this test binary re-run with `CW_FAKE_BROWSER_HELPER=1`, so no CEF is needed.
//! In GPU mode (castwright/castwright#431) the fake sends its frames over the view's GPU socket
//! the way the real helper does, a file standing in for the DMA-BUF.

use std::io::BufRead;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameWriter;
use castwright_core::plugin_url::BaseUrls;
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::browser::{BrowserHost, BrowserUnit};

/// One view of the fake helper: its frame file, and its GPU link in GPU mode.
struct FakeView {
    id: String,
    writer: FrameWriter,
    width: u32,
    height: u32,
    /// Its page doesn't load.
    failed: bool,
    #[cfg(unix)]
    gpu: Option<castwright_core::browser_gpu::GpuSender>,
}

/// Run as the fake helper: on `open`, write a 30 fps test pattern into the frame file, or in
/// GPU mode send it over the view's GPU socket.
#[test]
fn fake_helper_entry() {
    if std::env::var("CW_FAKE_BROWSER_HELPER").is_err() {
        return;
    }
    let gpu_mode = std::env::var("CASTWRIGHT_BROWSER_GPU").as_deref() == Ok("1");
    // The "DMA-BUF" every GPU frame hands over.
    #[cfg(unix)]
    let buffer = {
        let path = std::env::temp_dir().join(format!("cw-fake-dmabuf-{}", std::process::id()));
        let f = std::fs::File::create(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        f
    };
    let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str(&line) {
                let _ = tx.send(v);
            }
        }
    });
    let mut views: Vec<FakeView> = vec![];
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
                    // What it was told to open, for the plugin URL tests.
                    let _ = std::fs::write(
                        format!("{}.url", path.display()),
                        cmd["url"].as_str().unwrap_or_default(),
                    );
                    #[cfg(unix)]
                    // A view the test already closed has no socket left: no GPU link then.
                    let gpu = cmd["gpu"].as_str().filter(|_| gpu_mode).and_then(|p| {
                        castwright_core::browser_gpu::GpuSender::connect(std::path::Path::new(p))
                            .ok()
                    });
                    #[cfg(not(unix))]
                    let _ = gpu_mode;
                    let failed = cmd["url"] == "http://closed.test/";
                    // Opening an id again replaces its view, as the real helper does.
                    views.retain(|v| v.id != cmd["id"].as_str().unwrap());
                    views.push(FakeView {
                        id: cmd["id"].as_str().unwrap().into(),
                        writer: FrameWriter::create(&path, w, h).unwrap(),
                        width: w,
                        height: h,
                        failed,
                        #[cfg(unix)]
                        gpu,
                    });
                }
                Ok(cmd) if cmd["op"] == "close" => {
                    views.retain(|v| v.id != cmd["id"].as_str().unwrap())
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => std::process::exit(0),
            }
        }
        frame = frame.wrapping_add(1);
        for v in &mut views {
            if v.failed {
                v.writer.fail(-102, "ERR_CONNECTION_REFUSED");
                continue;
            }
            #[cfg(unix)]
            if let Some(gpu) = &mut v.gpu {
                use castwright_core::browser_gpu::{self as g, AckStatus, GpuFrame};
                use std::os::fd::AsFd;
                let f = GpuFrame {
                    width: v.width,
                    height: v.height,
                    stride: v.width * 4,
                    size: u64::from(v.width * v.height * 4),
                    modifier: g::MOD_INVALID,
                    fourcc: g::DRM_FORMAT_ARGB8888,
                    ..Default::default()
                };
                match gpu.send(f, buffer.as_fd(), g::ACK_TIMEOUT) {
                    Ok(Some(AckStatus::Refused)) => std::process::exit(g::FALLBACK_EXIT.into()),
                    Ok(_) => {}
                    Err(_) => v.gpu = None,
                }
                v.writer.beat();
                continue;
            }
            let buf = vec![frame; (v.width * v.height * 4) as usize];
            v.writer
                .write(&buf, v.width, v.height, v.width as usize * 4);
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

/// The least a view of the 30 fps fake should report. GitHub's macOS runners (3 vCPUs, no GPU,
/// timer coalescing) measured 9–13 fps where Linux runners and a real Mac see ~30 (#350), and
/// these tests are about sharing and isolating the helper, not its frame rate.
const MIN_FPS: f32 = if cfg!(target_os = "macos") { 5.0 } else { 20.0 };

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
        // The rate is measured over a window: wait for it to settle in range, not just for live.
        let h = settle(
            u,
            10,
            |h| matches!(h, UnitHealth::Live { fps: Some(f) } if (MIN_FPS..=35.0).contains(f)),
        );
        let UnitHealth::Live { fps: Some(f) } = h else {
            panic!("{h:?}")
        };
        assert!((MIN_FPS..=35.0).contains(&f), "fps {f}");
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

#[test]
fn a_page_that_didnt_load_fails_the_source_with_the_reason() {
    let mut u = BrowserUnit::new("closed", "http://closed.test/", 32, 32, 30, host());
    u.start().unwrap();
    let h = settle(&mut u, 10, |h| matches!(h, UnitHealth::Failed(_)));
    assert_eq!(
        h,
        UnitHealth::Failed("the page didn't load: ERR_CONNECTION_REFUSED".into())
    );
}

/// A plugin's `base_url` the test moves around: `None` is a plugin that's down.
#[derive(Default)]
struct Plugin(std::sync::Mutex<Option<String>>);

impl Plugin {
    fn set(&self, base: Option<&str>) {
        *self.0.lock().unwrap() = base.map(String::from);
    }
}

impl BaseUrls for Plugin {
    fn base_url(&self, plugin: &str) -> Result<String, String> {
        if plugin != "duplexchat" {
            return Err(format!("no plugin `{plugin}` is installed"));
        }
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "plugin `duplexchat` isn't running (backoff)".into())
    }
}

fn opened(u: &BrowserUnit) -> String {
    std::fs::read_to_string(format!("{}.url", u.frame_path().display())).unwrap_or_default()
}

fn plugin_unit(id: &str, host: &Arc<BrowserHost>, urls: &Arc<Plugin>) -> BrowserUnit {
    BrowserUnit::new(
        id,
        "plugin://duplexchat/overlay?size=22",
        32,
        32,
        30,
        host.clone(),
    )
    .with_plugin_urls(Some(urls.clone() as Arc<dyn BaseUrls>))
}

#[test]
fn a_plugin_url_opens_the_plugins_base_url() {
    let host = host();
    let urls = Arc::new(Plugin::default());
    urls.set(Some("http://127.0.0.1:3131"));
    let mut u = plugin_unit("plugin-resolve", &host, &urls);
    u.start().unwrap();
    assert_eq!(
        u.opened_url(),
        Some("http://127.0.0.1:3131/overlay?size=22")
    );
    assert!(matches!(
        settle(&mut u, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    assert_eq!(opened(&u), "http://127.0.0.1:3131/overlay?size=22");
}

#[test]
fn a_plugin_back_on_another_port_reloads_the_source() {
    let host = host();
    let urls = Arc::new(Plugin::default());
    urls.set(Some("http://127.0.0.1:3131"));
    let mut u = plugin_unit("plugin-move", &host, &urls);
    u.start().unwrap();
    assert!(matches!(
        settle(&mut u, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    urls.set(Some("http://127.0.0.1:3132/"));
    let h = settle(&mut u, 2, |h| matches!(h, UnitHealth::Failed(_)));
    let UnitHealth::Failed(why) = h else {
        panic!("{h:?}")
    };
    assert!(
        why.contains("moved to http://127.0.0.1:3132/overlay"),
        "{why}"
    );
    // The supervisor's restart opens the new address.
    u.stop();
    u.start().unwrap();
    assert!(matches!(
        settle(&mut u, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    assert_eq!(opened(&u), "http://127.0.0.1:3132/overlay?size=22");
}

#[test]
fn an_unknown_plugin_fails_to_start() {
    let host = host();
    let urls = Arc::new(Plugin::default());
    let mut u = BrowserUnit::new(
        "plugin-unknown",
        "plugin://echo/card",
        8,
        8,
        30,
        host.clone(),
    )
    .with_plugin_urls(Some(urls as Arc<dyn BaseUrls>));
    assert_eq!(u.start().unwrap_err(), "no plugin `echo` is installed");
    // Without plugins at all, too.
    let mut u = BrowserUnit::new("plugin-none", "plugin://echo/card", 8, 8, 30, host);
    assert!(u.start().unwrap_err().contains("isn't running"));
}

/// Crash isolation (#239): a plugin dying fails its own source and nothing else. The other
/// view on the same helper keeps painting, the helper isn't restarted, and the source comes
/// back once the plugin does.
#[test]
fn a_plugin_going_down_fails_only_its_own_source() {
    let host = host();
    let urls = Arc::new(Plugin::default());
    urls.set(Some("http://127.0.0.1:3131"));
    let mut chat = plugin_unit("plugin-down-chat", &host, &urls);
    let mut cam = BrowserUnit::new(
        "plugin-down-other",
        "http://127.0.0.1:8780/panel/meter",
        32,
        32,
        30,
        host.clone(),
    );
    chat.start().unwrap();
    cam.start().unwrap();
    for u in [&mut chat, &mut cam] {
        assert!(matches!(
            settle(u, 10, |h| matches!(h, UnitHealth::Live { .. })),
            UnitHealth::Live { .. }
        ));
    }
    let pid = host.pid();

    urls.set(None);
    let h = settle(&mut chat, 2, |h| matches!(h, UnitHealth::Failed(_)));
    assert_eq!(
        h,
        UnitHealth::Failed("plugin `duplexchat` isn't running (backoff)".into())
    );
    // What the supervisor does: stop, then retries that fail while the plugin is down.
    chat.stop();
    assert!(chat.start().is_err());
    assert!(chat.start().is_err());

    // Meanwhile the other source never stopped painting, on the same helper.
    let before = settle(
        &mut cam,
        10,
        |h| matches!(h, UnitHealth::Live { fps: Some(f) } if *f > MIN_FPS / 2.0),
    );
    assert!(
        matches!(before, UnitHealth::Live { fps: Some(f) } if f > MIN_FPS / 2.0),
        "{before:?}"
    );
    assert_eq!(host.pid(), pid, "the helper wasn't touched");

    // The plugin comes back (same port): the retry loads it.
    urls.set(Some("http://127.0.0.1:3131"));
    chat.start().unwrap();
    assert!(matches!(
        settle(&mut chat, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    assert!(matches!(
        settle(&mut cam, 1, |_| false),
        UnitHealth::Live { .. }
    ));
}

/// Takes GPU frames the way the engine's copier would, or refuses them all.
#[cfg(unix)]
#[derive(Default)]
struct Sink {
    refuse: bool,
    /// Fail the calibration step, as a misread buffer layout would.
    wrong_picture: bool,
    frames: std::sync::atomic::AtomicU64,
}

#[cfg(unix)]
impl castwright_media::browser::GpuFrameSink for Sink {
    fn frame(
        &self,
        f: &castwright_core::browser_gpu::GpuFrame,
        _fd: std::os::fd::BorrowedFd<'_>,
    ) -> castwright_core::browser_gpu::AckStatus {
        use castwright_core::browser_gpu::AckStatus;
        assert_eq!((f.width, f.height, f.stride), (32, 16, 128));
        self.frames
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.refuse {
            AckStatus::Refused
        } else {
            AckStatus::Copied
        }
    }

    fn calibration(&self) -> castwright_media::browser::Calibration {
        use castwright_media::browser::Calibration;
        if !self.wrong_picture {
            Calibration::Passed
        } else if self.frames.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            Calibration::Waiting
        } else {
            Calibration::Failed("the picture came out scrambled".into())
        }
    }
}

/// What the fake helper was last told to open for `u`.
#[cfg(unix)]
fn last_opened(u: &BrowserUnit) -> String {
    std::fs::read_to_string(format!("{}.url", u.frame_path().display())).unwrap_or_default()
}

#[cfg(unix)]
fn gpu_host() -> Arc<BrowserHost> {
    let host = Arc::into_inner(host()).unwrap();
    Arc::new(host.with_gpu(true))
}

/// Health until `want`, failing the test if the unit ever reports Failed.
#[cfg(unix)]
fn settle_never_failing(
    u: &mut dyn Unit,
    secs: u64,
    want: impl Fn(&UnitHealth) -> bool,
) -> UnitHealth {
    let t0 = Instant::now();
    loop {
        let h = u.health();
        assert!(!matches!(h, UnitHealth::Failed(_)), "{h:?}");
        if want(&h) || t0.elapsed() > Duration::from_secs(secs) {
            return h;
        }
        sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn a_gpu_source_goes_live_on_frames_over_its_socket_in_the_gpu_helper() {
    let (cpu, gpu) = (host(), gpu_host());
    let sink = Arc::new(Sink::default());
    let mut u = BrowserUnit::new("gpu-page", "about:blank", 32, 16, 30, cpu.clone())
        .on_gpu(gpu.clone(), sink.clone());
    assert!(u.on_gpu_helper());
    u.start().unwrap();
    let h = settle(
        &mut u,
        10,
        |h| matches!(h, UnitHealth::Live { fps: Some(f) } if *f >= MIN_FPS),
    );
    assert!(
        matches!(h, UnitHealth::Live { fps: Some(f) } if f >= MIN_FPS),
        "{h:?}"
    );
    assert!(sink.frames.load(std::sync::atomic::Ordering::Relaxed) > 0);
    // Nothing went through shared memory: the frames all came over the socket.
    let r = castwright_core::frame_shm::FrameReader::open(u.frame_path()).unwrap();
    assert_eq!(r.seq(), 0);
    assert!(gpu.gpu() && gpu.started());
    assert!(
        !cpu.started(),
        "no CPU helper for a config with only GPU sources"
    );
}

#[cfg(unix)]
#[test]
fn the_gpu_helper_starts_only_when_a_gpu_source_does() {
    let (cpu, gpu) = (host(), gpu_host());
    let mut a = BrowserUnit::new("cpu-page", "about:blank", 32, 16, 30, cpu.clone());
    assert!(!a.on_gpu_helper());
    a.start().unwrap();
    assert!(matches!(
        settle(&mut a, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    assert!(cpu.started());
    assert!(
        !gpu.started(),
        "CPU sources alone never start the GPU helper"
    );
    let mut b = BrowserUnit::new("gpu-page2", "about:blank", 32, 16, 30, cpu.clone())
        .on_gpu(gpu.clone(), Arc::new(Sink::default()));
    b.start().unwrap();
    assert!(gpu.started());
    assert_ne!(gpu.pid(), cpu.pid(), "a helper of its own");
}

#[cfg(unix)]
#[test]
fn a_gpu_helper_fallback_moves_only_its_own_sources_and_none_fails() {
    let (cpu, gpu) = (host(), gpu_host());
    // On the CPU helper from the start: must never notice.
    let mut plain = BrowserUnit::new("overlay", "about:blank", 32, 16, 30, cpu.clone());
    plain.start().unwrap();
    assert!(matches!(
        settle(&mut plain, 10, |h| matches!(h, UnitHealth::Live { .. })),
        UnitHealth::Live { .. }
    ));
    let cpu_pid = cpu.pid();
    // Two GPU sources: one whose frames the engine refuses, and one that never sends any.
    let mut refused = BrowserUnit::new("gpu-refused", "about:blank", 32, 16, 30, cpu.clone())
        .on_gpu(
            gpu.clone(),
            Arc::new(Sink {
                refuse: true,
                ..Default::default()
            }),
        );
    let mut other = BrowserUnit::new("gpu-other", "about:blank", 32, 16, 30, cpu.clone())
        .on_gpu(gpu.clone(), Arc::new(Sink::default()));
    refused.start().unwrap();
    other.start().unwrap();
    // No restart from the supervisor: each GPU source notices and reopens on the CPU helper,
    // never reporting Failed (which would show its fallback slate and back off).
    for u in [&mut refused, &mut other] {
        let t0 = Instant::now();
        loop {
            let h = settle_never_failing(u, 1, |h| matches!(h, UnitHealth::Live { .. }));
            if !u.on_gpu_helper()
                && matches!(h, UnitHealth::Live { .. })
                && castwright_core::frame_shm::FrameReader::open(u.frame_path())
                    .is_ok_and(|r| r.seq() > 0)
            {
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(15), "last {h:?}");
        }
        // The plain overlay carries on throughout.
        assert!(!matches!(plain.health(), UnitHealth::Failed(_)));
    }
    assert!(gpu.gave_up());
    assert_eq!(cpu.pid(), cpu_pid, "the CPU helper wasn't restarted");
    let h = settle_never_failing(&mut plain, 5, |h| matches!(h, UnitHealth::Live { .. }));
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
}

#[cfg(unix)]
#[test]
fn a_gpu_source_shows_the_calibration_pattern_first_then_its_page() {
    let (cpu, gpu) = (host(), gpu_host());
    let mut u = BrowserUnit::new(
        "calibrated",
        "https://example.invalid/intro",
        32,
        16,
        30,
        cpu.clone(),
    )
    .on_gpu(gpu.clone(), Arc::new(Sink::default()));
    u.start().unwrap();
    // The helper's first open is the pattern...
    let t0 = Instant::now();
    while !last_opened(&u).starts_with("data:text/html,") {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "never opened the pattern"
        );
        sleep(Duration::from_millis(20));
    }
    // ...and once it checks out, the page.
    let h = settle_never_failing(&mut u, 10, |h| matches!(h, UnitHealth::Live { .. }));
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
    let t0 = Instant::now();
    while last_opened(&u) != "https://example.invalid/intro" {
        assert!(t0.elapsed() < Duration::from_secs(5), "{}", last_opened(&u));
        sleep(Duration::from_millis(20));
    }
    assert!(u.on_gpu_helper());
}

#[cfg(unix)]
#[test]
fn a_wrong_picture_moves_only_that_source_to_the_cpu_and_the_gpu_helper_carries_on() {
    let (cpu, gpu) = (host(), gpu_host());
    let mut bad = BrowserUnit::new(
        "scrambled",
        "https://example.invalid/a",
        32,
        16,
        30,
        cpu.clone(),
    )
    .on_gpu(
        gpu.clone(),
        Arc::new(Sink {
            wrong_picture: true,
            ..Default::default()
        }),
    );
    let mut good = BrowserUnit::new("fine", "https://example.invalid/b", 32, 16, 30, cpu.clone())
        .on_gpu(gpu.clone(), Arc::new(Sink::default()));
    bad.start().unwrap();
    good.start().unwrap();
    let t0 = Instant::now();
    loop {
        let h = settle_never_failing(&mut bad, 1, |h| matches!(h, UnitHealth::Live { .. }));
        if !bad.on_gpu_helper()
            && matches!(h, UnitHealth::Live { .. })
            && castwright_core::frame_shm::FrameReader::open(bad.frame_path())
                .is_ok_and(|r| r.seq() > 0)
        {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(15), "last {h:?}");
    }
    assert_eq!(
        last_opened(&bad),
        "https://example.invalid/a",
        "its page, on the CPU"
    );
    // The GPU helper didn't give up, and its other source stays on it.
    assert!(!gpu.gave_up() && gpu.gpu());
    let h = settle_never_failing(&mut good, 10, |h| matches!(h, UnitHealth::Live { .. }));
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
    assert!(good.on_gpu_helper());
}

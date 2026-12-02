// SPDX-License-Identifier: AGPL-3.0-or-later
//! `castwright-browser`: the browser-source helper process.
//!
//! The engine starts one of these and sends it JSON lines on stdin:
//!
//! ```json
//! {"op":"open","id":"alerts","url":"https://…","width":1920,"height":1080,"fps":30,"shm":"/dev/shm/…"}
//! {"op":"active","id":"alerts","active":false}
//! {"op":"close","id":"alerts"}
//! ```
//!
//! A view that isn't on program can be marked inactive: it keeps running its scripts but
//! repaints once a second instead of at its frame rate, so it stays current without costing a
//! full-rate upload. Views open active.
//!
//! Each view renders off screen with a transparent background (CEF windowless rendering, CPU
//! paint) into its shared-memory frame file ([`castwright_core::frame_shm`]). The helper beats
//! every view's heartbeat twice a second and exits when stdin closes, so it never outlives the
//! engine. CEF re-executes this same binary for its renderer and GPU subprocesses.
#![allow(unsafe_code)] // CEF hands paint buffers over as raw pointers

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameWriter;
use cef::{args::Args, *};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Command {
    Open {
        id: String,
        url: String,
        width: u32,
        height: u32,
        fps: u32,
        shm: PathBuf,
    },
    Active {
        id: String,
        active: bool,
    },
    Close {
        id: String,
    },
}

/// How often an inactive view repaints.
const INACTIVE_INTERVAL: Duration = Duration::from_secs(1);

// ---- CEF app: process-wide switches -------------------------------------------------------

#[derive(Clone)]
struct HelperApp;

/// Set once CEF's browser context is ready. Browsers created before this lose their first
/// navigation (`ERR_ABORTED`), so `open` commands wait for it.
static CONTEXT_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Clone)]
struct HelperBrowserProcess;

wrap_browser_process_handler! {
    struct BrowserProcessHandlerBuilder {
        handler: HelperBrowserProcess,
    }

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            CONTEXT_READY.store(true, std::sync::atomic::Ordering::Release);
            debug(|| "context initialized".into());
        }
    }
}

wrap_app! {
    struct AppBuilder {
        app: HelperApp,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefStringUtf16>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(cl) = command_line else { return };

            for s in ["no-startup-window", "noerrdialogs", "hide-crash-restore-bubble", "disable-extensions",
                // An overlay renderer makes no requests of its own: no component updates,
                // sync, pings or telemetry — only what a source's page asks for.
                "disable-background-networking", "disable-component-update", "disable-sync",
                "disable-domain-reliability", "no-pings", "disable-client-side-phishing-detection"] {
                cl.append_switch(Some(&s.into()));
            }
            // Overlays play alert sounds and videos without a click.
            cl.append_switch_with_value(Some(&"autoplay-policy".into()), Some(&"no-user-gesture-required".into()));
            // No display connection needed: windowless rendering on a headless platform.
            cl.append_switch_with_value(Some(&"ozone-platform".into()), Some(&"headless".into()));
            // Phase 1 paints on the CPU (castwright/castwright#36). Without a display, ANGLE can't
            // start a GPU process anyway; software rendering also keeps the helper out of the
            // 4 GB VRAM budget. The GPU paint path comes with the wgpu compositor.
            for s in ["disable-gpu", "disable-gpu-compositing"] {
                cl.append_switch(Some(&s.into()));
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BrowserProcessHandlerBuilder::new(HelperBrowserProcess))
        }
    }
}

// ---- Render handler: one per view, writes paints into shared memory -----------------------

#[derive(Clone)]
struct ViewPainter {
    width: u32,
    height: u32,
    writer: Rc<RefCell<FrameWriter>>,
}

wrap_render_handler! {
    struct RenderHandlerBuilder {
        painter: ViewPainter,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            debug(|| format!("view_rect {}x{}", self.painter.width, self.painter.height));
            if let Some(rect) = rect {
                rect.width = self.painter.width as _;
                rect.height = self.painter.height as _;
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            match info {
                Some(info) => {
                    info.device_scale_factor = 1.0;
                    1
                }
                None => 0,
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            debug(|| format!("on_paint {width}x{height} null={}", buffer.is_null()));
            if type_ != PaintElementType::default() || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let (w, h) = (width as u32, height as u32);
            let len = w as usize * h as usize * 4;
            // SAFETY: CEF guarantees `buffer` holds width × height × 4 bytes of BGRA for the
            // duration of this call; we copy it out before returning.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, len) };
            self.painter.writer.borrow_mut().write(pixels, w, h, w as usize * 4);
        }
    }
}

// ---- Diagnostics: load and console events, logged under CASTWRIGHT_BROWSER_DEBUG ----------

#[derive(Clone)]
struct Diagnostics;

wrap_load_handler! {
    struct LoadHandlerBuilder {
        diag: Diagnostics,
    }

    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, http_status_code: ::std::os::raw::c_int) {
            let url = frame.map(|f| CefString::from(&f.url()).to_string()).unwrap_or_default();
            debug(|| format!("load end {url} (HTTP {http_status_code})"));
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            // Always worth knowing: a source showing nothing because its page didn't load.
            eprintln!(
                "castwright-browser: load failed {}: {} ({:?})",
                failed_url.map(|u| u.to_string()).unwrap_or_default(),
                error_text.map(|t| t.to_string()).unwrap_or_default(),
                error_code
            );
        }
    }
}

wrap_display_handler! {
    struct DisplayHandlerBuilder {
        diag: Diagnostics,
    }

    impl DisplayHandler {
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            source: Option<&CefString>,
            line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            debug(|| {
                format!(
                    "console {}:{line}: {}",
                    source.map(|s| s.to_string()).unwrap_or_default(),
                    message.map(|m| m.to_string()).unwrap_or_default()
                )
            });
            0
        }
    }
}

wrap_client! {
    struct ClientBuilder {
        render_handler: RenderHandler,
        load_handler: LoadHandler,
        display_handler: DisplayHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render_handler.clone())
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load_handler.clone())
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.display_handler.clone())
        }
    }
}

struct View {
    browser: Browser,
    writer: Rc<RefCell<FrameWriter>>,
    /// The interval at the view's own frame rate.
    base_interval: Duration,
    frame_interval: Duration,
    last_invalidate: Instant,
    fps: u32,
}

impl View {
    /// Repaints at the view's own rate when active, once a second when not. Becoming active
    /// asks for a frame straight away so the switch shows current content.
    fn set_active(&mut self, active: bool) {
        let interval = if active {
            self.base_interval
        } else {
            INACTIVE_INTERVAL.max(self.base_interval)
        };
        if interval == self.frame_interval {
            return;
        }
        self.frame_interval = interval;
        if let Some(host) = self.browser.host() {
            host.set_windowless_frame_rate(if active { self.fps as _ } else { 1 });
            if active {
                host.invalidate(PaintElementType::default());
                self.last_invalidate = Instant::now();
            }
        }
    }
}

fn open_view(
    width: u32,
    height: u32,
    fps: u32,
    url: &str,
    shm: &std::path::Path,
) -> Result<View, String> {
    let writer = Rc::new(RefCell::new(
        FrameWriter::create(shm, width, height)
            .map_err(|e| format!("frame file {}: {e}", shm.display()))?,
    ));
    let painter = ViewPainter {
        width,
        height,
        writer: writer.clone(),
    };
    let window_info = WindowInfo {
        windowless_rendering_enabled: true as _,
        // Windowless rendering is only supported in Alloy style; Chrome style (the default)
        // loads pages but never composites them into off-screen paints.
        runtime_style: RuntimeStyle::ALLOY,
        ..Default::default()
    };
    let settings = BrowserSettings {
        windowless_frame_rate: fps.clamp(1, 60) as _,
        background_color: 0, // fully transparent: overlays composite over the program
        ..Default::default()
    };
    // An in-memory request context per view. The on-disk default profile's network context
    // left every page request pending forever (no response, no error) on the G11.
    let mut context =
        request_context_create_context(Some(&RequestContextSettings::default()), None);
    let browser = browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut ClientBuilder::new(
            RenderHandlerBuilder::new(painter),
            LoadHandlerBuilder::new(Diagnostics),
            DisplayHandlerBuilder::new(Diagnostics),
        )),
        Some(&"about:blank".into()),
        Some(&settings),
        None,
        context.as_mut(),
    )
    .ok_or("CEF refused to create the browser")?;
    // Navigate after creation: the initial navigation of an off-screen browser can be
    // aborted (ERR_ABORTED) before it commits.
    if let Some(frame) = browser.main_frame() {
        frame.load_url(Some(&url.into()));
    }
    if let Some(host) = browser.host() {
        host.was_hidden(0);
        host.was_resized();
    }
    let fps = fps.clamp(1, 60);
    let base_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    Ok(View {
        browser,
        writer,
        base_interval,
        frame_interval: base_interval,
        last_invalidate: Instant::now(),
        fps,
    })
}

fn main() -> ExitCode {
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let Some(cmd) = args.as_cmd_line() else {
        return ExitCode::FAILURE;
    };
    let is_browser_process = cmd.has_switch(Some(&CefString::from("type"))) != 1;

    let mut app = AppBuilder::new(HelperApp);
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if !is_browser_process {
        // A CEF subprocess (renderer, GPU, utility) has finished.
        return ExitCode::from(code.clamp(0, 255) as u8);
    }

    let cache = std::env::temp_dir().join(format!("castwright-browser-{}", std::process::id()));
    let settings = Settings {
        windowless_rendering_enabled: true as _,
        external_message_pump: true as _,
        no_sandbox: true as _,
        root_cache_path: cache.to_string_lossy().as_ref().into(),
        log_severity: if std::env::var_os("CASTWRIGHT_BROWSER_DEBUG").is_some() {
            LogSeverity::VERBOSE
        } else {
            LogSeverity::WARNING
        },
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) != 1
    {
        eprintln!("castwright-browser: CEF failed to initialise");
        return ExitCode::FAILURE;
    }

    // stdin → commands, on a thread so the CEF loop never blocks on it.
    let (tx, rx) = mpsc::channel::<Command>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Command>(&line) {
                Ok(c) => {
                    if tx.send(c).is_err() {
                        break;
                    }
                }
                Err(e) => eprintln!("castwright-browser: bad command {line:?}: {e}"),
            }
        }
    });

    let mut views: BTreeMap<String, View> = BTreeMap::new();
    let mut last_beat = Instant::now();
    'run: loop {
        do_message_loop_work();
        while CONTEXT_READY.load(std::sync::atomic::Ordering::Acquire) {
            match rx.try_recv() {
                Ok(Command::Open {
                    id,
                    url,
                    width,
                    height,
                    fps,
                    shm,
                }) => {
                    if let Some(old) = views.remove(&id) {
                        close(old);
                    }
                    match open_view(width, height, fps, &url, &shm) {
                        Ok(v) => {
                            debug(|| format!("opened view {id}"));
                            views.insert(id, v);
                        }
                        Err(e) => eprintln!("castwright-browser: view {id}: {e}"),
                    }
                }
                Ok(Command::Active { id, active }) => {
                    if let Some(v) = views.get_mut(&id) {
                        v.set_active(active);
                        debug(|| format!("view {id} active={active}"));
                    }
                }
                Ok(Command::Close { id }) => {
                    if let Some(v) = views.remove(&id) {
                        close(v);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'run, // the engine is gone
            }
        }
        // Ask every view for a frame at its rate. With software compositing on the headless
        // platform, CEF only produces off-screen frames when asked.
        let now = Instant::now();
        for v in views.values_mut() {
            if now.duration_since(v.last_invalidate) >= v.frame_interval {
                if let Some(host) = v.browser.host() {
                    host.invalidate(PaintElementType::default());
                }
                v.last_invalidate = now;
            }
        }
        if now.duration_since(last_beat) >= Duration::from_millis(500) {
            for v in views.values() {
                v.writer.borrow().beat();
            }
            last_beat = now;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    for (_, v) in std::mem::take(&mut views) {
        close(v);
    }
    for _ in 0..50 {
        do_message_loop_work();
        std::thread::sleep(Duration::from_millis(10));
    }
    shutdown();
    let _ = std::fs::remove_dir_all(&cache);
    ExitCode::SUCCESS
}

/// `CASTWRIGHT_BROWSER_DEBUG=1` logs view and paint events to stderr.
fn debug(msg: impl FnOnce() -> String) {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("CASTWRIGHT_BROWSER_DEBUG").is_some()) {
        eprintln!("castwright-browser: {}", msg());
    }
}

fn close(v: View) {
    if let Some(host) = v.browser.host() {
        host.close_browser(1);
    }
}

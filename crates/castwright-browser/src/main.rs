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
//! A view paints when its content changes, at most at its frame rate. A page that animates
//! paints at that rate; a page that sits still costs nothing. A view that isn't on program can
//! be marked inactive: it keeps running its scripts but paints at most once a second, so it
//! stays current without costing a full-rate upload. Views open active.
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
            // The GPU paint experiment (castwright/castwright#431): its own flags, no CPU-only
            // switches, and an ozone platform only if the flags don't pick one.
            let extra = gpu_experiment_flags();
            if !extra.iter().any(|(k, _)| k == "ozone-platform") {
                // No display connection needed: windowless rendering on a headless platform.
                cl.append_switch_with_value(Some(&"ozone-platform".into()), Some(&"headless".into()));
            }
            for (k, v) in &extra {
                match v {
                    Some(v) => cl.append_switch_with_value(Some(&k.as_str().into()), Some(&v.as_str().into())),
                    None => cl.append_switch(Some(&k.as_str().into())),
                }
            }
            // Phase 1 paints on the CPU (castwright/castwright#36). Without a display, ANGLE can't
            // start a GPU process anyway; software rendering also keeps the helper out of the
            // 4 GB VRAM budget. The GPU paint path comes with the wgpu compositor.
            if !gpu_experiment() {
                for s in ["disable-gpu", "disable-gpu-compositing"] {
                    cl.append_switch(Some(&s.into()));
                }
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

        // The GPU paint experiment (#431): log what a GPU paint hands over. Nothing is drawn.
        #[cfg(target_os = "linux")]
        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if type_ != PaintElementType::default() {
                return;
            }
            let Some(info) = info else { return };
            let planes: Vec<String> = info
                .planes
                .iter()
                .take(info.plane_count.clamp(0, 4) as usize)
                .map(|p| format!("fd {} stride {} offset {} size {}", p.fd, p.stride, p.offset, p.size))
                .collect();
            gpu_paint_seen(format!(
                "planes {} [{}] modifier {:#018x} format {:?}",
                info.plane_count,
                planes.join("; "),
                info.modifier,
                info.format
            ));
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
    active: bool,
    fps: u32,
}

impl View {
    /// Caps paints at the view's own rate when active, once a second when not. Becoming
    /// active asks for a frame straight away so the switch shows current content.
    fn set_active(&mut self, active: bool) {
        if active == self.active {
            return;
        }
        self.active = active;
        if let Some(host) = self.browser.host() {
            host.set_windowless_frame_rate(if active { self.fps as _ } else { 1 });
            if active {
                host.invalidate(PaintElementType::default());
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
        shared_texture_enabled: gpu_experiment() as _,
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
    Ok(View {
        browser,
        writer,
        active: true,
        fps: fps.clamp(1, 60),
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
        // No forced repaints: CEF paints a view whenever its content changes, capped at the
        // view's frame rate. Forcing a repaint at that rate re-rendered pages that hadn't
        // changed, for about a quarter of a core across the bench's pages (R1, #114).
        let now = Instant::now();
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
/// The GPU paint experiment (#431) is on: `CASTWRIGHT_BROWSER_GPU=1`. Off, nothing changes.
fn gpu_experiment() -> bool {
    std::env::var("CASTWRIGHT_BROWSER_GPU").as_deref() == Ok("1")
}

/// The experiment's Chromium switches, from `CASTWRIGHT_BROWSER_FLAGS`
/// (`--use-angle=gl --ignore-gpu-blocklist …`). Empty unless the experiment is on.
fn gpu_experiment_flags() -> Vec<(String, Option<String>)> {
    if !gpu_experiment() {
        return Vec::new();
    }
    std::env::var("CASTWRIGHT_BROWSER_FLAGS")
        .unwrap_or_default()
        .split_whitespace()
        .map(|f| {
            let f = f.trim_start_matches('-');
            match f.split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                None => (f.to_string(), None),
            }
        })
        .collect()
}

/// Count GPU paints: the first in full, then the rate and the latest every 5 s.
fn gpu_paint_seen(what: String) {
    use std::sync::Mutex;
    static SEEN: Mutex<Option<(u64, Instant, u64)>> = Mutex::new(None);
    let mut s = SEEN.lock().unwrap();
    let (n, since, at_last) = s.get_or_insert((0, Instant::now(), 0));
    *n += 1;
    if *n == 1 {
        eprintln!("castwright-browser: gpu paint 1: {what}");
    }
    if since.elapsed() >= Duration::from_secs(5) {
        let fps = (*n - *at_last) as f64 / since.elapsed().as_secs_f64();
        eprintln!("castwright-browser: gpu paints {n} total, {fps:.1}/s: {what}");
        *since = Instant::now();
        *at_last = *n;
    }
}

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

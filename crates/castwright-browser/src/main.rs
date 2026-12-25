// SPDX-License-Identifier: AGPL-3.0-or-later
//! `castwright-browser`: the browser-source helper process.
//!
//! The engine starts one of these and sends it JSON lines on stdin:
//!
//! ```json
//! {"op":"open","id":"alerts","url":"https://…","width":1920,"height":1080,"fps":30,"shm":"/dev/shm/…"}
//! {"op":"active","id":"alerts","active":false}
//! {"op":"reload","id":"alerts"}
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
//!
//! A page that doesn't load (castwright/castwright#829) paints nothing: the view publishes one
//! empty frame, says why in the frame file, and drops Chromium's error page. The engine sees
//! the source as failed and opens it again with a backoff.
//!
//! GPU paint (castwright/castwright#431): the engine runs a second helper for sources with
//! `paint = "gpu"`, with `CASTWRIGHT_BROWSER_GPU=1` (and `0` for the CPU one). With that and
//! an X display, CEF paints on the GPU through X11 and hands each paint over as a DMA-BUF.
//! An `open` then carries a `"gpu"` socket path: the helper passes each paint's buffer to the
//! engine there and waits (up to 100 ms) for the engine to copy it before CEF reuses it
//! ([`castwright_core::browser_gpu`]). The frame file is still made and beaten. Without a
//! display the helper paints on the CPU as before; if nothing paints within a few seconds, or
//! the engine refuses GPU frames, it exits with status 75 and the engine restarts it on the
//! CPU. `CASTWRIGHT_BROWSER_FLAGS` adds Chromium switches in GPU mode, for experiments.
#![allow(unsafe_code)] // CEF hands paint buffers over as raw pointers and fds

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Mutex, OnceLock};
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
        /// The engine's socket for this view's GPU paints, when it takes them.
        #[serde(default)]
        gpu: Option<PathBuf>,
    },
    Active {
        id: String,
        active: bool,
    },
    /// Reload the page (castwright/castwright#474): for a source with `reload_when_active`,
    /// when a scene showing it goes on program.
    Reload {
        id: String,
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
            if gpu_mode() {
                // GPU paint (#431). CEF 158 shares GPU buffers only on X11: headless and Wayland
                // render on the GPU but fail to allocate them ("Unable to allocate frame for
                // first frame capture"). ANGLE on GL with Vulkan off is what delivered on the
                // bench (radeonsi under Xwayland).
                for (k, v) in gpu_switches() {
                    match v {
                        Some(v) => cl.append_switch_with_value(Some(&k.as_str().into()), Some(&v.as_str().into())),
                        None => cl.append_switch(Some(&k.as_str().into())),
                    }
                }
            } else {
                // No display connection needed: windowless rendering on a headless platform.
                cl.append_switch_with_value(Some(&"ozone-platform".into()), Some(&"headless".into()));
                // CPU paint (castwright/castwright#36): without a display, ANGLE can't start a GPU
                // process anyway; software rendering also keeps the helper out of the 4 GB VRAM
                // budget.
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
    id: Rc<str>,
    width: u32,
    height: u32,
    writer: Rc<RefCell<FrameWriter>>,
    /// The page didn't load: whatever paints from here on is Chromium's error page.
    failed: Rc<Cell<bool>>,
    /// Where GPU paints go: the engine's socket for this view.
    #[cfg(target_os = "linux")]
    gpu: Rc<RefCell<Option<GpuLink>>>,
}

/// A view's GPU paint link and how it's going.
#[cfg(target_os = "linux")]
struct GpuLink {
    sender: castwright_core::browser_gpu::GpuSender,
    copied: u64,
    late: u64,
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
            PAINTED.store(true, Ordering::Relaxed);
            if self.painter.failed.get() {
                return;
            }
            static SAID: AtomicBool = AtomicBool::new(false);
            if gpu_mode() && !SAID.swap(true, Ordering::Relaxed) {
                // CEF's GPU compositing is off after all (a GPU process that gave up, say).
                // Frames still arrive, through shared memory.
                eprintln!(
                    "castwright-browser: GPU mode, but CEF painted on the CPU; frames go through shared memory"
                );
            }
            let (w, h) = (width as u32, height as u32);
            let len = w as usize * h as usize * 4;
            // SAFETY: CEF guarantees `buffer` holds width × height × 4 bytes of BGRA for the
            // duration of this call; we copy it out before returning.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, len) };
            self.painter.writer.borrow_mut().write(pixels, w, h, w as usize * 4);
        }

        // A GPU paint (#431): hand the buffer to the engine and wait for its copy.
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
            PAINTED.store(true, Ordering::Relaxed);
            if self.painter.failed.get() {
                return;
            }
            self.painter.gpu_paint(info);
        }
    }
}

#[cfg(target_os = "linux")]
impl ViewPainter {
    fn gpu_paint(&self, info: &AcceleratedPaintInfo) {
        use castwright_core::browser_gpu::{self as wire, AckStatus, GpuFrame};
        let mut link = self.gpu.borrow_mut();
        let Some(l) = link.as_mut() else { return };
        if info.plane_count != 1 {
            // A compressed (DCC) or multi-plane layout: the engine imports one linear plane.
            request_fallback(format!(
                "CEF handed over {} planes; the engine takes one",
                info.plane_count
            ));
            return;
        }
        let fourcc = if info.format == ColorType::BGRA_8888 {
            wire::DRM_FORMAT_ARGB8888
        } else {
            wire::DRM_FORMAT_ABGR8888
        };
        let p = &info.planes[0];
        let Ok(offset) = u32::try_from(p.offset) else {
            return;
        };
        if p.fd < 0 {
            return;
        }
        let (width, height) = (self.width, self.height);
        let frame = GpuFrame {
            frame: 0,
            width,
            height,
            stride: p.stride,
            offset,
            size: p.size,
            modifier: info.modifier,
            fourcc,
            // CEF rounds small views' buffers up (400 px → 512); the engine logs it with any
            // import that fails.
            coded_width: u32::try_from(info.extra.coded_size.width).unwrap_or(0),
            coded_height: u32::try_from(info.extra.coded_size.height).unwrap_or(0),
        };
        // SAFETY: CEF owns the fd and keeps it open for the duration of this callback; it's
        // only borrowed here, to send a duplicate to the engine.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(p.fd) };
        match l.sender.send(frame, fd, wire::ACK_TIMEOUT) {
            Ok(Some(AckStatus::Copied)) => {
                l.copied += 1;
                if l.copied == 1 {
                    eprintln!(
                        "castwright-browser: view {}: GPU paint on: {}×{} BGRA (buffer {}×{}), stride {}, offset {}, modifier {:#018x}",
                        self.id,
                        width,
                        height,
                        info.extra.coded_size.width,
                        info.extra.coded_size.height,
                        p.stride,
                        p.offset,
                        info.modifier
                    );
                }
                debug(|| format!("view {}: GPU frame {} copied", self.id, l.copied));
            }
            Ok(Some(AckStatus::Dropped)) => {}
            Ok(Some(AckStatus::Refused)) => {
                request_fallback(format!("the engine refused view {}'s GPU frames", self.id));
            }
            Ok(None) => {
                l.late += 1;
                if l.late == 1 || l.late.is_multiple_of(100) {
                    eprintln!(
                        "castwright-browser: view {}: the engine didn't copy a GPU frame within {} ms; dropped it ({} so far)",
                        self.id,
                        wire::ACK_TIMEOUT.as_millis(),
                        l.late
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "castwright-browser: view {}: GPU frame socket: {e}; no more GPU frames for it",
                    self.id
                );
                *link = None;
            }
        }
    }
}

impl ViewPainter {
    /// The page didn't load: take down what the view shows, and tell the engine why.
    fn fail(&self, code: i32, name: &str) {
        self.failed.set(true);
        self.writer.borrow_mut().fail(code, name);
    }
}

// ---- Diagnostics: load and console events, logged under CASTWRIGHT_BROWSER_DEBUG ----------

#[derive(Clone)]
struct Diagnostics;

wrap_load_handler! {
    struct LoadHandlerBuilder {
        painter: ViewPainter,
    }

    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, http_status_code: ::std::os::raw::c_int) {
            let url = frame.map(|f| CefString::from(&f.url()).to_string()).unwrap_or_default();
            debug(|| format!("load end {url} (HTTP {http_status_code})"));
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let name = error_text.map(|t| t.to_string()).unwrap_or_default();
            // Always worth knowing: a source showing nothing because its page didn't load.
            eprintln!(
                "castwright-browser: load failed {}: {name} ({error_code:?})",
                failed_url.map(|u| u.to_string()).unwrap_or_default(),
            );
            // A frame inside the page failing leaves the page up. An aborted load was
            // superseded by another, or was never a page (a download): not a failure either.
            if frame.is_some_and(|f| f.is_main() == 1) && error_code != Errorcode::ABORTED {
                self.painter.fail(error_code.get_raw(), &name);
            }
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
    id: &str,
    width: u32,
    height: u32,
    fps: u32,
    url: &str,
    shm: &std::path::Path,
    gpu: Option<&std::path::Path>,
) -> Result<View, String> {
    let writer = Rc::new(RefCell::new(
        FrameWriter::create(shm, width, height)
            .map_err(|e| format!("frame file {}: {e}", shm.display()))?,
    ));
    // GPU paints go to the engine's socket for this view. Without one, they'd go nowhere.
    #[cfg(target_os = "linux")]
    let link = match gpu.filter(|_| gpu_mode()) {
        Some(path) => match castwright_core::browser_gpu::GpuSender::connect(path) {
            Ok(sender) => Some(GpuLink {
                sender,
                copied: 0,
                late: 0,
            }),
            Err(e) => {
                request_fallback(format!(
                    "can't reach the engine's GPU frame socket {}: {e}",
                    path.display()
                ));
                None
            }
        },
        None if gpu_mode() => {
            request_fallback(format!(
                "the engine opened view {id} without a GPU frame socket"
            ));
            None
        }
        None => None,
    };
    #[cfg(not(target_os = "linux"))]
    let _ = (id, gpu);
    let painter = ViewPainter {
        id: id.into(),
        width,
        height,
        writer: writer.clone(),
        failed: Rc::default(),
        #[cfg(target_os = "linux")]
        gpu: Rc::new(RefCell::new(link)),
    };
    let window_info = WindowInfo {
        windowless_rendering_enabled: true as _,
        // GPU paint: CEF hands each paint over as a DMA-BUF (`on_accelerated_paint`).
        shared_texture_enabled: gpu_mode() as _,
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
            RenderHandlerBuilder::new(painter.clone()),
            LoadHandlerBuilder::new(painter),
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

    match gpu_decision() {
        Ok(()) => eprintln!(
            "castwright-browser: painting on the GPU through X11 (DISPLAY={}); falls back to the CPU on its own",
            std::env::var("DISPLAY").unwrap_or_default()
        ),
        Err(why) if std::env::var(castwright_core::browser_gpu::ENV).as_deref() == Ok("1") => {
            eprintln!("castwright-browser: GPU paint off: {why}; painting on the CPU")
        }
        Err(_) => {}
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
        // `CASTWRIGHT_BROWSER_DEBUG_PORT=9333`: Chromium's DevTools on 127.0.0.1, to see
        // which pages and frames the renderers hold (#653). Off unless set. CEF takes it here,
        // not as a command-line switch.
        remote_debugging_port: debug_port(),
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
        if gpu_mode() {
            eprintln!(
                "castwright-browser: giving up on GPU paint; the engine restarts this helper on the CPU"
            );
            return ExitCode::from(castwright_core::browser_gpu::FALLBACK_EXIT);
        }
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
    // When the first view opened: GPU paint gets a few seconds from then to show up.
    let mut first_open: Option<Instant> = None;
    let mut exit = ExitCode::SUCCESS;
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
                    gpu,
                }) => {
                    if let Some(old) = views.remove(&id) {
                        close(old);
                    }
                    match open_view(&id, width, height, fps, &url, &shm, gpu.as_deref()) {
                        Ok(v) => {
                            debug(|| format!("opened view {id}"));
                            first_open.get_or_insert_with(Instant::now);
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
                Ok(Command::Reload { id }) => {
                    if let Some(v) = views.get(&id) {
                        v.browser.reload_ignore_cache();
                        debug(|| format!("view {id} reloaded"));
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
        if gpu_mode()
            && castwright_core::browser_gpu::first_paint_overdue(
                first_open,
                PAINTED.load(Ordering::Relaxed),
                now,
            )
        {
            request_fallback(format!(
                "nothing painted within {} s of the first view",
                castwright_core::browser_gpu::FIRST_PAINT_TIMEOUT.as_secs()
            ));
        }
        if let Some(why) = FALLBACK.lock().unwrap().as_ref() {
            eprintln!(
                "castwright-browser: giving up on GPU paint: {why}; the engine restarts this helper on the CPU"
            );
            exit = ExitCode::from(castwright_core::browser_gpu::FALLBACK_EXIT);
            break 'run;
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
    exit
}

/// Set by any paint, CPU or GPU: the GPU-mode watchdog's evidence that painting works.
static PAINTED: AtomicBool = AtomicBool::new(false);
/// Why GPU paint should stop, once something has said so: the main loop then exits for the
/// engine to restart the helper on the CPU.
static FALLBACK: Mutex<Option<String>> = Mutex::new(None);

/// Ask for a restart on the CPU. Only the first reason is kept, and only in GPU mode.
fn request_fallback(why: String) {
    if gpu_mode() {
        FALLBACK.lock().unwrap().get_or_insert(why);
    }
}

/// Whether this helper paints on the GPU: asked for, on Linux, with an X display.
fn gpu_decision() -> Result<(), &'static str> {
    castwright_core::browser_gpu::helper_mode(
        std::env::var(castwright_core::browser_gpu::ENV)
            .ok()
            .as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

fn gpu_mode() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| gpu_decision().is_ok())
}

/// The Chromium switches for GPU paint, then any from `CASTWRIGHT_BROWSER_FLAGS`
/// (`--use-angle=gles …`) for experiments on the bench.
fn gpu_switches() -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = [
        ("ozone-platform", Some("x11")),
        ("use-gl", Some("angle")),
        ("use-angle", Some("gl")),
        ("disable-features", Some("Vulkan")),
        ("ignore-gpu-blocklist", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.map(String::from)))
    .collect();
    for f in std::env::var("CASTWRIGHT_BROWSER_FLAGS")
        .unwrap_or_default()
        .split_whitespace()
    {
        let f = f.trim_start_matches('-');
        let (k, v) = match f.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (f.to_string(), None),
        };
        out.retain(|(o, _)| *o != k);
        out.push((k, v));
    }
    out
}

/// `CASTWRIGHT_BROWSER_DEBUG_PORT`, if it's a port: 0 (off) otherwise.
fn debug_port() -> i32 {
    parse_debug_port(
        std::env::var("CASTWRIGHT_BROWSER_DEBUG_PORT")
            .ok()
            .as_deref(),
    )
}

fn parse_debug_port(v: Option<&str>) -> i32 {
    v.and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .map_or(0, i32::from)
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

#[cfg(test)]
mod tests {
    use super::parse_debug_port;

    #[test]
    fn the_devtools_port_is_off_unless_a_usable_port_is_set() {
        assert_eq!(parse_debug_port(None), 0);
        assert_eq!(parse_debug_port(Some("")), 0);
        assert_eq!(parse_debug_port(Some("nope")), 0);
        assert_eq!(parse_debug_port(Some("80")), 0, "no privileged ports");
        assert_eq!(parse_debug_port(Some("70000")), 0);
        assert_eq!(parse_debug_port(Some(" 9333 ")), 9333);
    }
}

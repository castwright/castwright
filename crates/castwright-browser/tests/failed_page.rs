// SPDX-License-Identifier: AGPL-3.0-or-later
//! The real helper, CEF and all, on pages that don't load (castwright/castwright#829): nothing
//! of Chromium's white error page may reach a frame. CPU paint, so no display is needed.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameReader;

const W: u32 = 320;
const H: u32 = 180;

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    shm: PathBuf,
}

impl Helper {
    fn start(name: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_castwright-browser"))
            .env("CASTWRIGHT_BROWSER_GPU", "0")
            .stdin(Stdio::piped())
            .spawn()
            .expect("the helper starts");
        let stdin = child.stdin.take();
        let shm = std::env::temp_dir().join(format!("cw-{name}-{}", std::process::id()));
        Self { child, stdin, shm }
    }

    fn send(&mut self, cmd: serde_json::Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{cmd}").expect("the helper takes commands");
    }

    /// Open the view afresh, as the engine's restart does, and wait for its frame file.
    fn open(&mut self, url: &str) -> FrameReader {
        let _ = std::fs::remove_file(&self.shm);
        let shm = self.shm.clone();
        self.send(serde_json::json!({
            "op": "open", "id": "page", "url": url, "width": W, "height": H, "fps": 30, "shm": shm,
        }));
        let mut r = None;
        wait("the frame file", || {
            r = FrameReader::open(&self.shm).ok();
            r.is_some()
        });
        r.unwrap()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Closing stdin is how the engine stops it.
        drop(self.stdin.take());
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.shm);
    }
}

/// A web server with one page, until dropped.
struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(port: u16, html: String) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("the port is free");
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let Ok((mut c, _)) = listener.accept() else {
                    sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = c.set_nonblocking(false);
                let _ = c.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = c.read(&mut [0; 4096]);
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(t.elapsed() < Duration::from_secs(30), "no {what} in 30 s");
        sleep(Duration::from_millis(10));
    }
}

/// The latest frame's top-left pixel, BGRA.
fn corner(r: &FrameReader) -> Option<[u8; 4]> {
    r.with_latest(|px| [px[0], px[1], px[2], px[3]])
        .map(|(_, px)| px)
}

/// Every frame for the next two seconds is empty: long enough for the error page to paint.
fn stays_empty(r: &FrameReader) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(2) {
        if let Some((seq, empty)) = r.with_latest(|px| px.iter().all(|b| *b == 0)) {
            assert!(empty, "frame {seq} shows something");
        }
        sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_page_that_doesnt_load_paints_nothing_until_it_does() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/");
    let mut helper = Helper::start("failed-page");

    // Nothing is serving it: an empty frame, and the reason.
    let r = helper.open(&url);
    wait("error", || r.error().is_some());
    assert_eq!(r.error().as_deref(), Some("ERR_CONNECTION_REFUSED"));
    stays_empty(&r);

    // The engine opens it again once it's up: the page, though a frame inside it can't load.
    let html = "<body style='margin:0;background:#00f'>\
                <iframe src='http://127.0.0.1:1/' style='margin-top:100px'></iframe>";
    let server = Server::start(port, html.into());
    let r = helper.open(&url);
    wait("page", || corner(&r) == Some([255, 0, 0, 255]));
    sleep(Duration::from_secs(1));
    assert_eq!(r.error(), None, "a failed inner frame isn't a failed page");
    assert_eq!(corner(&r), Some([255, 0, 0, 255]));

    // Gone again at a reload: the old page comes down too.
    drop(server);
    helper.send(serde_json::json!({ "op": "reload", "id": "page" }));
    wait("error", || r.error().is_some());
    stays_empty(&r);
}

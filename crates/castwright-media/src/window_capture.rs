// SPDX-License-Identifier: AGPL-3.0-or-later
//! KDE (Wayland) window capture through the desktop portal.
//!
//! The first start shows the desktop's "share a window" picker; the portal returns a restore
//! token, and every later start passes it back so the same window resumes with no prompt
//! (Phase 0 R13). Each start may return a new token (KDE returns the same one), and whatever
//! comes back is saved through a [`TokenStore`]. Frames come from `pipewiresrc` on the portal's PipeWire fd — DMA-BUF on the
//! G11 — with `media.type=Video` set, without which WirePlumber 0.5 refuses to link the stream.

use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use castwright_core::preflight::NO_WINDOW;
use castwright_core::unit::{Unit, UnitHealth};

use crate::MediaCaps;
use crate::frames::{FrameHook, Mailbox};
use crate::pipeline::PipelineUnit;

/// Where restore tokens live between runs, keyed by source id.
pub trait TokenStore: Send + Sync {
    fn load(&self, key: &str) -> Option<String>;
    fn save(&self, key: &str, token: &str);
}

/// Tokens kept in memory only — tests, and engines run without a state dir.
#[derive(Default)]
pub struct MemoryTokenStore(Mutex<BTreeMap<String, String>>);

impl TokenStore for MemoryTokenStore {
    fn load(&self, key: &str) -> Option<String> {
        self.0.lock().unwrap().get(key).cloned()
    }
    fn save(&self, key: &str, token: &str) {
        self.0.lock().unwrap().insert(key.into(), token.into());
    }
}

/// What the portal handshake hands back.
struct Shared {
    fd: OwnedFd,
    node: u32,
    token: Option<String>,
}

struct Handshake {
    result: Receiver<Result<Shared, String>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Handshake {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub struct WindowCaptureUnit {
    key: String,
    store: Arc<dyn TokenStore>,
    caps: MediaCaps,
    stall_after: Duration,
    /// How long to wait for someone to pick a window before calling it failed.
    pick_timeout: Duration,
    handshake: Option<Handshake>,
    started: Option<Instant>,
    fd: Option<OwnedFd>,
    inner: Option<PipelineUnit>,
    mailbox: Mailbox,
    on_frame: Option<FrameHook>,
}

impl WindowCaptureUnit {
    pub fn new(key: impl Into<String>, store: Arc<dyn TokenStore>, caps: MediaCaps) -> Self {
        Self {
            key: key.into(),
            store,
            caps,
            stall_after: Duration::from_secs(3),
            pick_timeout: Duration::from_secs(300),
            handshake: None,
            started: None,
            fd: None,
            inner: None,
            mailbox: Mailbox::default(),
            on_frame: None,
        }
    }

    /// Where this capture's latest frame lands, across restarts.
    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }

    /// Hand frames to `hook` instead of the mailbox (in a source host).
    pub fn on_frame(mut self, hook: Option<FrameHook>) -> Self {
        self.on_frame = hook;
        self
    }

    pub fn pick_timeout(mut self, d: Duration) -> Self {
        self.pick_timeout = d;
        self
    }

    fn pipeline(&self, fd: i32, node: u32) -> String {
        let convert = if self.caps.va {
            "vapostproc ! video/x-raw,format=BGRA"
        } else {
            "videoconvert ! video/x-raw,format=BGRA"
        };
        // keepalive-time: an idle window sends no frames; resending the last one keeps it
        // from looking stalled.
        format!(
            "pipewiresrc fd={fd} path={node} do-timestamp=true keepalive-time=500 \
             stream-properties=\"props,media.type=Video,media.category=Capture,media.role=Screen\" \
             ! {convert} ! identity name=cw-tap silent=true ! appsink name=cw-out max-buffers=1 drop=true sync=false"
        )
    }
}

/// Run the portal handshake on its own thread and runtime (the supervisor calls units from
/// synchronous code), then keep the session open until told to stop.
fn spawn_handshake(token: Option<String>) -> Handshake {
    let (tx, rx) = mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("cw-portal".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(format!("runtime: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let mut stop_rx = stop_rx;
                // The handshake can wait on the portal indefinitely (a window picker nobody
                // answers), so a stop has to cut it short at every step: `stop` joins this
                // thread while the supervisor is locked, and a join that never returns froze
                // every unit, the status API and going off air.
                let opened = async {
                    let proxy = Screencast::new()
                        .await
                        .map_err(|e| format!("screen-cast portal unavailable: {e}"))?;
                    let session = proxy
                        .create_session(Default::default())
                        .await
                        .map_err(|e| format!("portal session: {e}"))?;
                    Ok::<_, String>((proxy, session))
                };
                let (proxy, session) = tokio::select! {
                    r = opened => match r {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    },
                    _ = &mut stop_rx => return,
                };
                let run = async {
                    proxy
                        .select_sources(
                            &session,
                            SelectSourcesOptions::default()
                                .set_sources(SourceType::WINDOW)
                                .set_cursor_mode(CursorMode::EMBEDDED)
                                .set_multiple(false)
                                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                                .set_restore_token(token.as_deref()),
                        )
                        .await
                        .and_then(|r| r.response())
                        .map_err(|e| format!("choosing sources: {e}"))?;
                    let streams = proxy
                        .start(&session, None, Default::default())
                        .await
                        .and_then(|r| r.response())
                        .map_err(|e| format!("{NO_WINDOW} ({e})"))?;
                    let node = streams
                        .streams()
                        .first()
                        .ok_or("the portal returned no stream")?
                        .pipe_wire_node_id();
                    let token = streams.restore_token().map(str::to_owned);
                    let fd = proxy
                        .open_pipe_wire_remote(&session, Default::default())
                        .await
                        .map_err(|e| format!("PipeWire remote: {e}"))?;
                    Ok::<_, String>(Shared { fd, node, token })
                };
                let outcome = tokio::select! {
                    r = run => Some(r),
                    _ = &mut stop_rx => None,
                };
                match outcome {
                    Some(Ok(shared)) => {
                        let _ = tx.send(Ok(shared));
                        let _ = stop_rx.await; // keep the session alive while capturing
                    }
                    Some(Err(e)) => {
                        let _ = tx.send(Err(e));
                    }
                    None => {}
                }
                // Every way out closes the session. One left open keeps its window picker and
                // its window streams alive in the portal: retries piled up 40 of them on the
                // bench and the portal's GPU use climbed with them.
                let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
            });
        })
        .expect("spawn portal thread");
    Handshake {
        result: rx,
        stop: Some(stop_tx),
        thread: Some(thread),
    }
}

impl Unit for WindowCaptureUnit {
    fn start(&mut self) -> Result<(), String> {
        let token = self.store.load(&self.key);
        self.handshake = Some(spawn_handshake(token));
        self.started = Some(Instant::now());
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
        self.handshake = None; // Drop closes the portal session
        self.fd = None;
        self.started = None;
    }

    fn health(&mut self) -> UnitHealth {
        if let Some(inner) = &mut self.inner {
            return inner.health();
        }
        let Some(hs) = &self.handshake else {
            return UnitHealth::Failed("not running".into());
        };
        match hs.result.try_recv() {
            Ok(Ok(shared)) => {
                if let Some(t) = &shared.token {
                    self.store.save(&self.key, t);
                }
                let desc = self.pipeline(shared.fd.as_raw_fd(), shared.node);
                self.fd = Some(shared.fd);
                let mut inner = PipelineUnit::new(desc, self.stall_after)
                    .with_mailbox(self.mailbox.clone())
                    .on_frame(self.on_frame.clone());
                if let Err(e) = inner.start() {
                    return UnitHealth::Failed(e);
                }
                self.inner = Some(inner);
                UnitHealth::Starting
            }
            Ok(Err(e)) => UnitHealth::Failed(e),
            Err(TryRecvError::Disconnected) => UnitHealth::Failed("portal thread ended".into()),
            Err(TryRecvError::Empty) => {
                if self
                    .started
                    .is_some_and(|t| t.elapsed() > self.pick_timeout)
                {
                    UnitHealth::Failed(format!(
                        "{NO_WINDOW} yet — if no share dialog is showing, the desktop's screen-cast \
                         service may be stuck (restart plasma-xdg-desktop-portal-kde)"
                    ))
                } else {
                    UnitHealth::Starting
                }
            }
        }
    }
}

impl Drop for WindowCaptureUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trips() {
        let s = MemoryTokenStore::default();
        assert_eq!(s.load("pulseview"), None);
        s.save("pulseview", "abc");
        assert_eq!(s.load("pulseview").as_deref(), Some("abc"));
    }

    #[test]
    fn pipeline_declares_media_type_and_keeps_alpha() {
        let u = WindowCaptureUnit::new(
            "w",
            Arc::new(MemoryTokenStore::default()),
            MediaCaps {
                va: true,
                va_jpeg: false,
                va_decode: false,
                dmabuf: false,
                videotoolbox: false,
            },
        );
        let d = u.pipeline(42, 172);
        assert!(d.starts_with("pipewiresrc fd=42 path=172"), "{d}");
        assert!(
            d.contains("media.type=Video"),
            "WirePlumber 0.5 won't link without it: {d}"
        );
        assert!(
            d.contains("keepalive-time=500") && d.contains("format=BGRA") && d.contains("cw-tap"),
            "{d}"
        );
    }
}

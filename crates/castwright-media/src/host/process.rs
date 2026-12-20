// SPDX-License-Identifier: AGPL-3.0-or-later
//! Both ends of a source host: [`serve`] runs in the host process, [`HostUnit`] in the engine.
#![allow(unsafe_code)]
// DMA-BUF frames are Linux's: elsewhere their bookkeeping sits unused.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_core::model::Source;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::glib::translate::{FromGlib, IntoGlib};
#[cfg(target_os = "linux")]
use gstreamer_allocators as gst_alloc;
use gstreamer_allocators::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use super::transport::{Channel, Memory, SharedMemory, Socket};
use super::wire::{self, Header, Kind, MAX_MESSAGE, Message};
use crate::frames::{DelayLine, FrameHook, FrameSource, Mailbox};
use crate::window_capture::TokenStore;
use crate::{Context, MediaCaps};

/// The socket's fd number in the host.
const HOST_FD: RawFd = 3;
/// Frames the engine may hold at once. The host drops new frames beyond that rather than
/// block its pipeline on a slow engine.
const MAX_HELD: usize = 3;
/// Slots in a shared-memory ring: the frames the engine may hold, and one to write into.
const RING_SLOTS: u32 = MAX_HELD as u32 + 1;
/// How often the host reports its source's health.
const STATUS_EVERY: Duration = Duration::from_millis(500);
/// A host that hasn't reported for this long is treated as hung.
const SILENT_AFTER: Duration = Duration::from_secs(5);
/// Decoder buffers remembered by inode before the host starts numbering afresh (a decoder that
/// renegotiates makes a new pool).
const MAX_IDS: usize = 64;

// ---------------------------------------------------------------------------------------------
// Helpers

fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn inode(fd: BorrowedFd) -> io::Result<u64> {
    // SAFETY: a zeroed stat is valid to write into, and `fd` is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.st_ino)
}

// ---------------------------------------------------------------------------------------------
// The host

/// The host's ring: a memfd of `RING_SLOTS` slots, sent to the engine once.
struct Ring {
    map: Memory,
    slot: usize,
    generation: u64,
}

#[derive(Default)]
struct Sending {
    seq: u64,
    caps: Option<gst::Caps>,
    /// Decoder buffer inode → the id the engine knows it by.
    ids: HashMap<u64, u32>,
    next_id: u32,
    /// DMA-BUF frames the engine holds, keeping their buffers out of the decoder's pool.
    held: HashMap<u32, gst::Sample>,
    ring: Option<Ring>,
    generations: u64,
    /// Ring slots the engine holds.
    slots: HashSet<u32>,
    dropped: u64,
}

struct Sender {
    sock: Arc<Socket>,
    st: Mutex<Sending>,
}

impl Sender {
    fn send(&self, sample: gst::Sample) {
        if let Err(e) = self.try_send(sample) {
            if e.kind() == io::ErrorKind::BrokenPipe || e.kind() == io::ErrorKind::ConnectionReset {
                // The engine has gone; so do we.
                std::process::exit(0);
            }
            eprintln!("source host: couldn't send a frame: {e}");
        }
    }

    fn try_send(&self, sample: gst::Sample) -> io::Result<()> {
        let sock = &*self.sock;
        let (Some(buf), Some(caps)) = (sample.buffer(), sample.caps()) else {
            return Ok(());
        };
        if caps
            .structure(0)
            .is_some_and(|s| s.name().starts_with("audio/"))
        {
            return self.send_audio(sock, buf);
        }
        let mut st = self.st.lock().unwrap();
        if st.caps.as_ref().is_none_or(|c| c.as_ref() != caps) {
            sock.send(&Message::with_payload(Kind::Caps, caps.to_string()), None)?;
            st.caps = Some(caps.to_owned());
        }
        st.seq += 1;
        let t_ready = now_ns();
        let mut h = Header::new(Kind::Frame);
        h.seq = st.seq;
        h.t_ready = t_ready;
        if let Some(meta) = buf.meta::<gst_video::VideoMeta>() {
            h.width = meta.width();
            h.height = meta.height();
            h.format = meta.format().into_glib() as u32;
            h.planes = meta.n_planes().min(4);
            for i in 0..h.planes as usize {
                h.offsets[i] = meta.offset()[i] as u32;
                h.strides[i] = meta.stride()[i];
            }
        }
        let dmabuf = caps
            .features(0)
            .is_some_and(|f| f.contains("memory:DMABuf"));
        #[cfg(target_os = "linux")]
        if dmabuf {
            return self.send_dmabuf(sock, &mut st, &sample, buf, h);
        }
        #[cfg(not(target_os = "linux"))]
        if dmabuf {
            return Err(io::Error::other("DMA-BUF frames exist only on Linux"));
        }
        self.send_slot(sock, &mut st, buf, caps, h)
    }

    /// Sound in the mixer's format, cut to fit a message.
    fn send_audio(&self, sock: &Socket, buf: &gst::BufferRef) -> io::Result<()> {
        let map = buf
            .map_readable()
            .map_err(|_| io::Error::other("couldn't map a sound buffer"))?;
        let t_ready = now_ns();
        // Whole stereo float frames per message.
        let most = (MAX_MESSAGE - wire::HEADER) / 8 * 8;
        for chunk in map.chunks(most) {
            let mut m = Message::with_payload(Kind::Audio, chunk);
            m.header.t_ready = t_ready;
            sock.send(&m, None)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn send_dmabuf(
        &self,
        sock: &Socket,
        st: &mut Sending,
        sample: &gst::Sample,
        buf: &gst::BufferRef,
        mut h: Header,
    ) -> io::Result<()> {
        if h.planes == 0 || buf.n_memory() != 1 {
            return Err(io::Error::other(
                "a DMA-BUF frame without VideoMeta or in pieces",
            ));
        }
        let mem = buf.peek_memory(0);
        let Some(dm) = mem.downcast_memory_ref::<gst_alloc::DmaBufMemory>() else {
            return Err(io::Error::other("caps say DMA-BUF but the memory isn't"));
        };
        // SAFETY: the sample (held by our caller) owns the fd and keeps it open.
        let fd = unsafe { BorrowedFd::borrow_raw(dm.fd()) };
        let ino = inode(fd)?;
        if st.ids.len() >= MAX_IDS && !st.ids.contains_key(&ino) {
            st.ids.clear();
        }
        let known = st.ids.get(&ino).copied();
        // Drop the frame (before numbering a new buffer, whose fd would otherwise never be
        // sent) if the engine already holds all it may, or this very buffer.
        if st.held.len() >= MAX_HELD || known.is_some_and(|id| st.held.contains_key(&id)) {
            st.dropped += 1;
            return Ok(());
        }
        let (id, new) = match known {
            Some(id) => (id, false),
            None => {
                let id = st.next_id;
                st.next_id = st.next_id.wrapping_add(1);
                st.ids.insert(ino, id);
                (id, true)
            }
        };
        h.id = id;
        h.size = mem.size() as u64;
        sock.send(&Message::new(h), new.then_some(fd))?;
        st.held.insert(id, sample.clone());
        Ok(())
    }

    fn send_slot(
        &self,
        sock: &Socket,
        st: &mut Sending,
        buf: &gst::BufferRef,
        caps: &gst::CapsRef,
        mut h: Header,
    ) -> io::Result<()> {
        let info = gst_video::VideoInfo::from_caps(caps)
            .map_err(|e| io::Error::other(format!("frame caps: {e}")))?;
        if h.planes == 0 {
            h.width = info.width();
            h.height = info.height();
            h.format = info.format().into_glib() as u32;
            h.planes = info.n_planes().min(4);
            for i in 0..h.planes as usize {
                h.offsets[i] = info.offset()[i] as u32;
                h.strides[i] = info.stride()[i];
            }
        }
        let need = info.size().max(buf.size());
        if st.ring.as_ref().is_none_or(|r| r.slot < need) {
            st.generations += 1;
            st.ring = Some(self.new_ring(sock, need, st.generations)?);
            st.slots.clear();
        }
        let ring = st.ring.as_ref().unwrap();
        let Some(slot) = (0..RING_SLOTS).find(|s| !st.slots.contains(s)) else {
            st.dropped += 1;
            return Ok(());
        };
        let map = buf
            .map_readable()
            .map_err(|_| io::Error::other("couldn't map a frame"))?;
        let n = map.len().min(ring.slot);
        // SAFETY: slot `slot` lies inside the mapping, and the engine has released it.
        unsafe {
            std::ptr::copy_nonoverlapping(
                map.as_ptr(),
                ring.map.as_ptr().add(slot as usize * ring.slot),
                n,
            );
        }
        h.kind = Kind::Slot;
        h.id = slot;
        h.seq = ring.generation;
        h.size = n as u64;
        sock.send(&Message::new(h), None)?;
        st.slots.insert(slot);
        Ok(())
    }

    fn new_ring(&self, sock: &Socket, slot: usize, generation: u64) -> io::Result<Ring> {
        let len = slot * RING_SLOTS as usize;
        let (fd, map) = Memory::create(len)?;
        let mut h = Header::new(Kind::Ring);
        h.id = RING_SLOTS;
        h.seq = generation;
        h.size = slot as u64;
        sock.send(&Message::new(h), Some(fd.as_fd()))?;
        Ok(Ring {
            map,
            slot,
            generation,
        })
    }

    fn release(&self, m: &Message) {
        let mut st = self.st.lock().unwrap();
        match m.header.kind {
            Kind::ReleaseFrame => {
                st.held.remove(&m.header.id);
            }
            Kind::ReleaseSlot
                if st
                    .ring
                    .as_ref()
                    .is_some_and(|r| r.generation == m.header.seq) =>
            {
                st.slots.remove(&m.header.id);
            }
            _ => {}
        }
    }
}

/// Run this process as a source host. Its fd 3 is a socket to the engine, which sends the
/// source first. Returns the exit code: 1 when the source fails (after saying why), 0 when the
/// engine goes, 2 when the host couldn't start at all.
pub fn serve() -> i32 {
    // SAFETY: the engine starts hosts with the socket on fd 3, and nothing else here owns it.
    let sock = Arc::new(unsafe { Socket::from_raw_fd(HOST_FD) });
    // Not PR_SET_PDEATHSIG: that fires when the engine *thread* that started us ends, and the
    // supervisor starts units from threads that come and go.
    // SAFETY: getppid can't fail.
    let engine = unsafe { libc::getppid() };
    let fail = |why: String| {
        let _ = sock.send(&wire::status(&UnitHealth::Failed(why.clone())), None);
        eprintln!("source host: {why}");
        2
    };
    let mut buf = vec![0; MAX_MESSAGE];
    let cfg = match sock.recv(&mut buf) {
        Ok(Some((m, _))) if m.header.kind == Kind::Config => m,
        Ok(Some(_)) => return fail("the engine's first message wasn't the source".into()),
        Ok(None) => return 0,
        Err(e) => return fail(format!("couldn't read the source: {e}")),
    };
    let (source, caps, token, secrets) = match parse_config(&cfg.payload) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    if let Err(e) = gst::init() {
        return fail(format!("GStreamer init: {e}"));
    }
    let sender = Arc::new(Sender {
        sock: sock.clone(),
        st: Default::default(),
    });
    let hook: FrameHook = {
        let sender = sender.clone();
        Arc::new(move |sample| sender.send(sample))
    };
    let ctx = Context {
        caps,
        tokens: Arc::new(HostTokens {
            sock: sock.clone(),
            token: Mutex::new(token),
        }),
        browser: Arc::new(crate::browser::BrowserHost::new(
            crate::browser::BrowserHost::default_program(),
        )),
        browser_gpu: None,
        frames: Default::default(),
        program: Default::default(),
        on_frame: Some(hook),
        data: None,
        // Browser sources never run in a source host (`hostable`).
        plugin_urls: None,
        // Only what the engine looked up for this source: the host reads no keyring.
        secrets: Some(Arc::new(move |r: &str| {
            secrets
                .get(r)
                .cloned()
                .unwrap_or_else(|| Err(format!("`{r}` wasn't handed to the source host")))
        })),
    };
    if !super::hostable(&source) {
        return fail("this kind of source can't run in a source host".into());
    }
    let Some(mut unit) = crate::source_unit_in(&source, &ctx) else {
        return fail("this build can't run that kind of source".into());
    };
    // Releases from the engine. End-of-file means the engine has gone: so do we.
    {
        let (sock, sender) = (sock.clone(), sender.clone());
        std::thread::Builder::new()
            .name("cw-host-releases".into())
            .spawn(move || {
                let mut buf = vec![0; MAX_MESSAGE];
                loop {
                    match sock.recv(&mut buf) {
                        Ok(Some((m, _))) => sender.release(&m),
                        Ok(None) | Err(_) => std::process::exit(0),
                    }
                }
            })
            .expect("spawn the release thread");
    }
    let report = |h: &UnitHealth| {
        if sock.send(&wire::status(h), None).is_err() {
            std::process::exit(0);
        }
    };
    report(&UnitHealth::Starting);
    if let Err(e) = unit.start() {
        report(&UnitHealth::Failed(e));
        return 1;
    }
    loop {
        std::thread::sleep(STATUS_EVERY);
        // A host never outlives the engine, even if end-of-file never reached it.
        // SAFETY: getppid can't fail.
        if unsafe { libc::getppid() } != engine {
            unit.stop();
            return 0;
        }
        let h = unit.health();
        report(&h);
        if matches!(h, UnitHealth::Failed(_)) {
            unit.stop();
            return 1;
        }
    }
}

/// What the engine looked up for a source host: reference → what it holds, or why not.
type HandedSecrets = std::collections::HashMap<String, Result<String, String>>;

fn parse_config(
    payload: &[u8],
) -> Result<(Source, MediaCaps, Option<String>, HandedSecrets), String> {
    let v: serde_json::Value =
        serde_json::from_slice(payload).map_err(|e| format!("the source settings: {e}"))?;
    let source = serde_json::from_value(v["source"].clone())
        .map_err(|e| format!("the source settings: {e}"))?;
    let flag = |k: &str| v[k].as_bool().unwrap_or(false);
    // Read by hand, never through serde's errors, which can quote a value.
    let secrets = v["secrets"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(r, s)| {
                    let got = match (s["value"].as_str(), s["error"].as_str()) {
                        (Some(v), _) => Ok(v.to_string()),
                        (None, Some(e)) => Err(e.to_string()),
                        (None, None) => Err(format!("`{r}` came without a value")),
                    };
                    (r.clone(), got)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((
        source,
        MediaCaps {
            va: flag("va"),
            va_jpeg: flag("va_jpeg"),
            va_decode: flag("va_decode"),
            dmabuf: flag("dmabuf"),
            videotoolbox: flag("videotoolbox"),
        },
        v["token"].as_str().map(String::from),
        secrets,
    ))
}

/// The references a source needs looked up before its host starts: an RTSP camera's login.
fn secret_refs(source: &Source) -> Vec<&str> {
    match &source.kind {
        castwright_core::model::SourceKind::Rtsp {
            credentials_ref: Some(r),
            ..
        } => vec![r.as_str()],
        _ => vec![],
    }
}

fn config(
    source: &Source,
    caps: MediaCaps,
    token: Option<String>,
    secrets: Option<&crate::rtsp::Secrets>,
) -> Result<Vec<u8>, String> {
    let handed: serde_json::Map<String, serde_json::Value> = secret_refs(source)
        .into_iter()
        .map(|r| {
            let got = match secrets {
                Some(resolve) => resolve(r),
                None => Err("nothing here can look it up".into()),
            };
            let entry = match got {
                Ok(v) => serde_json::json!({ "value": v }),
                Err(e) => serde_json::json!({ "error": e }),
            };
            (r.to_string(), entry)
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "source": source,
        "va": caps.va,
        "va_jpeg": caps.va_jpeg,
        "va_decode": caps.va_decode,
        "dmabuf": caps.dmabuf,
        "videotoolbox": caps.videotoolbox,
        "token": token,
        "secrets": handed,
    }))
    .map_err(|e| e.to_string())
}

/// A window capture's restore token in a host: the engine's saved one to start with, and any
/// new one sent back for the engine to keep.
struct HostTokens {
    sock: Arc<Socket>,
    token: Mutex<Option<String>>,
}

impl crate::window_capture::TokenStore for HostTokens {
    fn load(&self, _key: &str) -> Option<String> {
        self.token.lock().unwrap().clone()
    }
    fn save(&self, _key: &str, token: &str) {
        *self.token.lock().unwrap() = Some(token.into());
        let _ = self
            .sock
            .send(&Message::with_payload(Kind::Token, token), None);
    }
}

// ---------------------------------------------------------------------------------------------
// The engine side

/// Lets a frame go when the last thing holding it does.
struct Release {
    sock: Arc<Socket>,
    kind: Kind,
    id: u32,
    generation: u64,
}

impl Drop for Release {
    fn drop(&mut self) {
        let mut h = Header::new(self.kind);
        h.id = self.id;
        h.seq = self.generation;
        // A host that has gone has nothing to release.
        let _ = self.sock.send(&Message::new(h), None);
    }
}

/// The engine's view of a frame token: one byte, so GStreamer will wrap it in a buffer.
struct Token {
    _release: Release,
    byte: [u8; 1],
}

impl AsRef<[u8]> for Token {
    fn as_ref(&self) -> &[u8] {
        &self.byte
    }
}

/// One slot of the host's ring, as a buffer's memory. Releases the slot when dropped.
struct SlotView {
    map: Arc<Memory>,
    at: usize,
    len: usize,
    _release: Release,
}

impl AsRef<[u8]> for SlotView {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `at..at + len` lies inside the mapping (checked when the slot arrived), which
        // `map` keeps alive, and the host doesn't write the slot until we release it.
        unsafe { std::slice::from_raw_parts(self.map.as_ptr().add(self.at), self.len) }
    }
}

/// What the reader thread learns, for `health`.
struct Heard {
    health: UnitHealth,
    at: Instant,
    gone: bool,
}

/// A source running in a source host. Frames land in [`mailbox`](Self::mailbox) like an
/// in-process source's; the host's health is the unit's, and a host that dies, hangs or
/// fails makes the unit `Failed` so the supervisor restarts it.
pub struct HostUnit {
    source: Source,
    caps: MediaCaps,
    program: PathBuf,
    args: Vec<String>,
    mailbox: Mailbox,
    tokens: Arc<dyn TokenStore>,
    /// Looks up the source's secrets (an RTSP camera's login) at each spawn.
    secrets: Option<crate::rtsp::Secrets>,
    child: Option<Child>,
    sock: Option<Arc<Socket>>,
    reader: Option<JoinHandle<()>>,
    /// Feeds the source's sound into the mixer's channel for it.
    audio: Option<gst::Pipeline>,
    heard: Arc<Mutex<Heard>>,
}

impl HostUnit {
    /// `program` with `args` (and then the source's id) must run [`serve`].
    pub fn new(source: Source, caps: MediaCaps, program: PathBuf, args: Vec<String>) -> Self {
        Self {
            source,
            caps,
            program,
            args,
            mailbox: Mailbox::default(),
            tokens: Arc::new(crate::window_capture::MemoryTokenStore::default()),
            secrets: None,
            child: None,
            sock: None,
            reader: None,
            audio: None,
            heard: Arc::new(Mutex::new(Heard {
                health: UnitHealth::Starting,
                at: Instant::now(),
                gone: false,
            })),
        }
    }

    /// The source's latest frame. The same mailbox survives restarts.
    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }

    /// The host's process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Keep window-capture restore tokens here (the engine's store).
    pub fn with_tokens(mut self, tokens: Arc<dyn TokenStore>) -> Self {
        self.tokens = tokens;
        self
    }

    /// Look secrets up here (the engine's keyring) and hand them to the host over its socket.
    pub fn with_secrets(mut self, secrets: Option<crate::rtsp::Secrets>) -> Self {
        self.secrets = secrets;
        self
    }

    /// Run `source` in a host and register its mailbox with the compositor's frames.
    pub fn for_source(
        source: &Source,
        ctx: &Context,
        program: PathBuf,
        args: Vec<String>,
    ) -> Box<dyn Unit> {
        let unit = Self::new(source.clone(), ctx.caps, program, args)
            .with_tokens(ctx.tokens.clone())
            .with_secrets(ctx.secrets.clone());
        if source.kind.has_video() {
            ctx.frames
                .insert(source.id.as_str(), FrameSource::Mailbox(unit.mailbox()));
        }
        Box::new(unit)
    }

    fn spawn(&mut self) -> Result<(), String> {
        let (ours, theirs) = Socket::pair().map_err(|e| format!("socket: {e}"))?;
        let theirs_raw = theirs.as_raw_fd();
        let mut cmd = Command::new(&self.program);
        // The source's id last, so `ps` says which source each host runs.
        cmd.args(&self.args)
            .arg(self.source.id.as_str())
            .stdin(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if theirs_raw == HOST_FD {
                    if libc::fcntl(HOST_FD, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(theirs_raw, HOST_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("couldn't start the source host: {e}"))?;
        drop(theirs);
        let sock = Arc::new(ours);
        let payload = config(
            &self.source,
            self.caps,
            self.tokens.load(self.source.id.as_str()),
            self.secrets.as_ref(),
        )?;
        if let Err(e) = sock.send(&Message::with_payload(Kind::Config, payload), None) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("couldn't hand the source to its host: {e}"));
        }
        *self.heard.lock().unwrap() = Heard {
            health: UnitHealth::Starting,
            at: Instant::now(),
            gone: false,
        };
        let audio = if self.source.kind.has_video() {
            None
        } else {
            match audio_feed(&self.source) {
                Ok(p) => Some(p),
                Err(e) => {
                    let mut child = child;
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            }
        };
        let delay = match self.source.video_delay_ms {
            0 => None,
            ms => Some(
                DelayLine::new(
                    self.source.id.as_str(),
                    self.mailbox.clone(),
                    Duration::from_millis(u64::from(ms)),
                )
                .map_err(|e| format!("couldn't start the video delay: {e}"))?,
            ),
        };
        let reader = Reader {
            sock: sock.clone(),
            mailbox: self.mailbox.clone(),
            delay,
            heard: self.heard.clone(),
            id: self.source.id.as_str().to_string(),
            tokens: self.tokens.clone(),
            audio: audio.as_ref().and_then(|p| {
                p.by_name("cw-in")
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            }),
        };
        self.audio = audio;
        self.reader = Some(
            std::thread::Builder::new()
                .name(format!("cw-host-{}", self.source.id.as_str()))
                .spawn(move || reader.run())
                .map_err(|e| e.to_string())?,
        );
        self.child = Some(child);
        self.sock = Some(sock);
        Ok(())
    }
}

/// The engine-side end of a hosted audio source: what the host sends, into the channel the
/// mixer reads. Paced by the host (a live device, or a file played in real time), so unsynced.
fn audio_feed(source: &Source) -> Result<gst::Pipeline, String> {
    gst::init().map_err(|e| format!("GStreamer init: {e}"))?;
    let desc = format!(
        "appsrc name=cw-in is-live=true do-timestamp=true format=time caps={} \
         ! queue max-size-time=200000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
         ! interaudiosink sync=false channel={}",
        crate::MIX_CAPS.replace(' ', ""),
        crate::audio_channel(source.id.as_str())
    );
    let p = gst::parse::launch(&desc)
        .map_err(|e| format!("the audio feed: {e}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "the audio feed isn't a pipeline".to_string())?;
    crate::inter_audio::watch(p.upcast_ref());
    if let Err(e) = p.set_state(gst::State::Playing) {
        let _ = p.set_state(gst::State::Null);
        return Err(format!("the audio feed won't play: {e}"));
    }
    Ok(p)
}

/// Why a host's process ended, in words.
fn ended(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (_, Some(libc::SIGKILL)) => "the source's process was killed".into(),
        (_, Some(sig)) => format!("the source's process crashed (signal {sig})"),
        (Some(0), _) => "the source's process exited".into(),
        (Some(code), _) => format!("the source's process exited with code {code}"),
        _ => "the source's process ended".into(),
    }
}

impl Unit for HostUnit {
    fn start(&mut self) -> Result<(), String> {
        self.stop();
        self.spawn()
    }

    fn stop(&mut self) {
        if let Some(sock) = self.sock.take() {
            // The host sees end-of-file and exits.
            sock.shutdown();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(p) = self.audio.take() {
            let _ = p.set_state(gst::State::Null);
        }
        // A stopped source shows nothing rather than its last frame forever.
        *self.mailbox.lock().unwrap() = None;
    }

    fn health(&mut self) -> UnitHealth {
        let Some(child) = &mut self.child else {
            return UnitHealth::Failed("not running".into());
        };
        let heard = self.heard.lock().unwrap();
        // The host's own reason, when it said why it's going, beats how it went.
        if let UnitHealth::Failed(why) = &heard.health {
            return UnitHealth::Failed(why.clone());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return UnitHealth::Failed(ended(status));
        }
        if heard.gone {
            // A killed process's socket closes a moment before the process can be reaped:
            // give it that moment, so the reason says how it ended.
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(10));
                if let Ok(Some(status)) = child.try_wait() {
                    return UnitHealth::Failed(ended(status));
                }
            }
            return UnitHealth::Failed("the source's process closed its connection".into());
        }
        if heard.at.elapsed() >= SILENT_AFTER {
            return UnitHealth::Failed("the source's process stopped answering".into());
        }
        heard.health.clone()
    }
}

impl Drop for HostUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The engine's end of one host's socket: frames into the mailbox, status into `heard`.
struct Reader {
    sock: Arc<Socket>,
    mailbox: Mailbox,
    /// Holds each frame `video_delay_ms` before the mailbox sees it; `None` for no delay.
    delay: Option<DelayLine>,
    heard: Arc<Mutex<Heard>>,
    id: String,
    tokens: Arc<dyn TokenStore>,
    audio: Option<gst_app::AppSrc>,
}

impl Reader {
    fn run(self) {
        let mut buf = vec![0; MAX_MESSAGE];
        let mut caps: Option<gst::Caps> = None;
        let mut buffers: HashMap<u32, OwnedFd> = HashMap::new();
        let mut ring: Option<(Arc<Memory>, usize, u64)> = None;
        #[cfg(target_os = "linux")]
        let alloc = gst_alloc::DmaBufAllocator::new();
        let mut warned = false;
        loop {
            let (m, fd) = match self.sock.recv(&mut buf) {
                Ok(Some(v)) => v,
                Ok(None) => break,
                Err(e) => {
                    eprintln!("source {}: lost its host: {e}", self.id);
                    break;
                }
            };
            let h = m.header;
            let made = match h.kind {
                Kind::Status => {
                    let mut heard = self.heard.lock().unwrap();
                    heard.at = Instant::now();
                    if let Ok(health) = wire::health(&m) {
                        heard.health = health;
                    }
                    continue;
                }
                Kind::Token => {
                    if let Ok(t) = std::str::from_utf8(&m.payload) {
                        self.tokens.save(&self.id, t);
                    }
                    continue;
                }
                Kind::Audio => {
                    if let Some(src) = &self.audio {
                        let _ = src.push_buffer(gst::Buffer::from_slice(m.payload));
                    }
                    continue;
                }
                Kind::Caps => {
                    caps = std::str::from_utf8(&m.payload)
                        .ok()
                        .and_then(|s| s.parse::<gst::Caps>().ok());
                    continue;
                }
                Kind::Ring => {
                    ring = fd.and_then(|fd| {
                        let slot = h.size as usize;
                        let len = slot.checked_mul(h.id as usize)?;
                        Memory::map(fd.as_fd(), len, false)
                            .ok()
                            .map(|map| (Arc::new(map), slot, h.seq))
                    });
                    continue;
                }
                Kind::Frame => {
                    if let Some(fd) = fd {
                        buffers.insert(h.id, fd);
                    }
                    #[cfg(target_os = "linux")]
                    let made = self.dmabuf_frame(&h, buffers.get(&h.id), &alloc);
                    #[cfg(not(target_os = "linux"))]
                    let made = Err("DMA-BUF frames exist only on Linux".to_string());
                    made
                }
                Kind::Slot => self.slot_frame(&h, ring.as_ref()),
                _ => continue,
            };
            match (made, &caps) {
                (Ok(buffer), Some(caps)) => {
                    let sample = gst::Sample::builder().buffer(&buffer).caps(caps).build();
                    match &self.delay {
                        // Copied: the frame's slot goes back to the host when `sample` drops.
                        Some(line) => {
                            if let Err(e) = line.push(&sample)
                                && !warned
                            {
                                eprintln!("source {}: couldn't delay a frame: {e}", self.id);
                                warned = true;
                            }
                        }
                        None => *self.mailbox.lock().unwrap() = Some(sample),
                    }
                }
                // Dropping `buffer` (or never making it) releases the frame.
                (Ok(_), None) => {}
                (Err(e), _) => {
                    if !warned {
                        eprintln!(
                            "source {}: a frame from its host was unusable: {e}",
                            self.id
                        );
                        warned = true;
                    }
                }
            }
        }
        // The last frame stays in the mailbox: a dead source holds its picture until it's
        // restarted (or a slate replaces it).
        self.heard.lock().unwrap().gone = true;
    }

    fn release(&self, kind: Kind, id: u32, generation: u64) -> Release {
        Release {
            sock: self.sock.clone(),
            kind,
            id,
            generation,
        }
    }

    #[cfg(target_os = "linux")]
    fn dmabuf_frame(
        &self,
        h: &Header,
        fd: Option<&OwnedFd>,
        alloc: &gst_alloc::DmaBufAllocator,
    ) -> Result<gst::Buffer, String> {
        let release = self.release(Kind::ReleaseFrame, h.id, 0);
        let fd = fd.ok_or("a frame in a buffer the host never sent")?;
        let fd = fd.try_clone().map_err(|e| e.to_string())?;
        // SAFETY: `fd` is a DMA-BUF the host sent, now owned by the memory.
        let mem = unsafe { alloc.alloc_dmabuf(fd, h.size as usize) }.map_err(|e| e.to_string())?;
        let mut buffer = gst::Buffer::new();
        {
            let b = buffer.get_mut().unwrap();
            b.append_memory(mem);
            add_video_meta(b, h)?;
            let token = gst::Buffer::from_slice(Token {
                _release: release,
                byte: [0],
            });
            gst::meta::ParentBufferMeta::add(b, &token);
        }
        Ok(buffer)
    }

    fn slot_frame(
        &self,
        h: &Header,
        ring: Option<&(Arc<Memory>, usize, u64)>,
    ) -> Result<gst::Buffer, String> {
        let release = self.release(Kind::ReleaseSlot, h.id, h.seq);
        let (map, slot, generation) = ring.ok_or("a frame before its ring")?;
        let at = *slot * h.id as usize;
        let len = h.size as usize;
        if *generation != h.seq || len > *slot || at + len > map.len() {
            return Err("a frame outside its ring".into());
        }
        let mut buffer = gst::Buffer::from_slice(SlotView {
            map: map.clone(),
            at,
            len,
            _release: release,
        });
        add_video_meta(buffer.get_mut().unwrap(), h)?;
        Ok(buffer)
    }
}

fn add_video_meta(b: &mut gst::BufferRef, h: &Header) -> Result<(), String> {
    if h.planes == 0 {
        return Ok(());
    }
    let n = h.planes.min(4) as usize;
    let offsets: Vec<usize> = h.offsets[..n].iter().map(|&o| o as usize).collect();
    // SAFETY: the host sent a GstVideoFormat value; an unknown one maps to Unknown.
    let format = unsafe { gst_video::VideoFormat::from_glib(h.format as i32) };
    gst_video::VideoMeta::add_full(
        b,
        gst_video::VideoFrameFlags::empty(),
        format,
        h.width,
        h.height,
        &offsets,
        &h.strides[..n],
    )
    .map(|_| ())
    .map_err(|e| format!("frame layout: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(credentials_ref: Option<&str>) -> Source {
        let mut v = serde_json::json!({
            "id": "cam", "name": "Cam", "kind": "rtsp", "uri": "rtsp://192.0.2.64/x",
        });
        if let Some(r) = credentials_ref {
            v["credentials_ref"] = r.into();
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_cameras_login_is_handed_to_its_host_and_nothing_else_is() {
        let secrets: crate::rtsp::Secrets = Arc::new(|r| match r {
            "keyring:castwright/cam" => Ok("admin:hunter2-secret".into()),
            _ => Err("not in the keyring".into()),
        });
        let caps = MediaCaps::default();
        let p = config(
            &camera(Some("keyring:castwright/cam")),
            caps,
            None,
            Some(&secrets),
        )
        .unwrap();
        let (source, _, _, handed) = parse_config(&p).unwrap();
        assert_eq!(source, camera(Some("keyring:castwright/cam")));
        assert_eq!(
            handed.get("keyring:castwright/cam"),
            Some(&Ok("admin:hunter2-secret".to_string()))
        );
        assert_eq!(handed.len(), 1);

        // A lookup that fails reaches the host as the reason, not a value.
        let p = config(
            &camera(Some("keyring:castwright/gone")),
            caps,
            None,
            Some(&secrets),
        )
        .unwrap();
        let (_, _, _, handed) = parse_config(&p).unwrap();
        assert_eq!(
            handed.get("keyring:castwright/gone"),
            Some(&Err("not in the keyring".to_string()))
        );

        // Nothing is looked up for a camera without a login, or any other source.
        let asked = Arc::new(Mutex::new(0));
        let counting: crate::rtsp::Secrets = {
            let asked = asked.clone();
            Arc::new(move |_| {
                *asked.lock().unwrap() += 1;
                Err("asked".into())
            })
        };
        let pattern: Source = serde_json::from_value(
            serde_json::json!({"id": "bars", "name": "Bars", "kind": "test-pattern"}),
        )
        .unwrap();
        for s in [camera(None), pattern] {
            let p = config(&s, caps, None, Some(&counting)).unwrap();
            assert!(parse_config(&p).unwrap().3.is_empty());
        }
        assert_eq!(*asked.lock().unwrap(), 0);
    }
}

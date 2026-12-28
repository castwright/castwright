// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser frames painted on the GPU (castwright/castwright#431): how the browser helper hands
//! a frame CEF painted on the GPU to the engine, and when it paints on the CPU instead.
//!
//! In GPU mode CEF paints each view into a DMA-BUF it owns and reuses as soon as its paint
//! callback returns. So for every paint the helper sends a [`GpuFrame`] over the view's Unix
//! socket with the buffer's fd riding along (`SCM_RIGHTS`), and waits for the engine's ack:
//! the engine imports the buffer, copies it into a texture of its own on the GPU, waits for
//! the copy, then acks. An ack later than [`ACK_TIMEOUT`] drops that frame — CEF is never held
//! up for longer.
//!
//! Shared memory ([`crate::frame_shm`]) stays the fallback, and the helper keeps beating each
//! view's frame file in GPU mode, so a view's health reads the same either way. The helper
//! paints on the CPU when GPU mode wasn't asked for or there's no X display
//! ([`helper_mode`]); it exits with [`FALLBACK_EXIT`] when GPU paints don't start
//! ([`first_paint_overdue`]) or the engine refuses them ([`AckStatus::Refused`]), and the
//! engine starts it again on the CPU.
//!
//! The wire format is fixed-size little-endian records: a 64-byte [`GpuFrame`] one way, a
//! 16-byte ack the other. Both processes come from the same build, so there's one version.

use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

/// How long the helper waits for the engine to copy a frame before it drops the frame and
/// lets CEF carry on.
pub const ACK_TIMEOUT: Duration = Duration::from_millis(100);
/// How long a GPU-mode helper waits, from its first view, for a paint of any kind before it
/// gives up on the GPU.
pub const FIRST_PAINT_TIMEOUT: Duration = Duration::from_secs(8);
/// The helper's exit status for "start me again on the CPU".
pub const FALLBACK_EXIT: u8 = 75;
/// The environment variable that turns GPU paint on (`1`), for the engine and the helper.
pub const ENV: &str = "CASTWRIGHT_BROWSER_GPU";

/// `DRM_FORMAT_ARGB8888`: B, G, R, A bytes in memory — CEF's `BGRA_8888`.
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// `DRM_FORMAT_ABGR8888`: R, G, B, A bytes in memory — CEF's `RGBA_8888`.
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
/// `DRM_FORMAT_MOD_LINEAR`.
pub const MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID`: the producer didn't say (an implicit modifier).
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const MAGIC: u32 = u32::from_le_bytes(*b"CWGF");
const VERSION: u32 = 1;
/// A [`GpuFrame`] on the wire.
pub const FRAME_LEN: usize = 64;
/// An ack on the wire: frame number, status, padding.
pub const ACK_LEN: usize = 16;

/// How a buffer's pixels are laid out, as far as its modifier says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferLayout {
    /// `DRM_FORMAT_MOD_LINEAR`: rows at the plane's stride.
    Linear,
    /// `DRM_FORMAT_MOD_INVALID`: the driver's own layout, recorded with the buffer. **Not**
    /// linear: on the bench (radeonsi under Xwayland) these buffers are tiled, and reading
    /// them as rows scrambled the picture into streaks. Only an import that asks the driver
    /// for the buffer's layout reads them right.
    Implicit,
}

/// The layout a buffer with `modifier` has, or `None` for an explicit tiled or compressed
/// modifier, which the import doesn't take.
pub fn buffer_layout(modifier: u64) -> Option<BufferLayout> {
    match modifier {
        MOD_LINEAR => Some(BufferLayout::Linear),
        MOD_INVALID => Some(BufferLayout::Implicit),
        _ => None,
    }
}

/// One GPU paint: a single-plane buffer whose fd travels alongside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuFrame {
    /// Counts up from 1 per view; acks name it.
    pub frame: u64,
    pub width: u32,
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: u32,
    /// Where the plane starts in the buffer.
    pub offset: u32,
    /// The plane's size in bytes, as CEF reports it.
    pub size: u64,
    pub modifier: u64,
    /// A DRM fourcc ([`DRM_FORMAT_ARGB8888`] or [`DRM_FORMAT_ABGR8888`]).
    pub fourcc: u32,
    /// The buffer's size as CEF allocated it (0 if it didn't say). An implicit-layout import
    /// makes its image at this size, which must match the buffer's own metadata (#852). Rows
    /// can be padded past it: a 400 px view at stride 1664 is still a 400 px buffer.
    pub coded_width: u32,
    pub coded_height: u32,
}

impl GpuFrame {
    pub fn encode(&self) -> [u8; FRAME_LEN] {
        let mut b = [0u8; FRAME_LEN];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&VERSION.to_le_bytes());
        b[8..16].copy_from_slice(&self.frame.to_le_bytes());
        b[16..20].copy_from_slice(&self.width.to_le_bytes());
        b[20..24].copy_from_slice(&self.height.to_le_bytes());
        b[24..28].copy_from_slice(&self.stride.to_le_bytes());
        b[28..32].copy_from_slice(&self.offset.to_le_bytes());
        b[32..40].copy_from_slice(&self.size.to_le_bytes());
        b[40..48].copy_from_slice(&self.modifier.to_le_bytes());
        b[48..52].copy_from_slice(&self.fourcc.to_le_bytes());
        b[52..56].copy_from_slice(&self.coded_width.to_le_bytes());
        b[56..60].copy_from_slice(&self.coded_height.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; FRAME_LEN]) -> io::Result<Self> {
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        if u32_at(0) != MAGIC || u32_at(4) != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a Castwright GPU frame",
            ));
        }
        Ok(Self {
            frame: u64_at(8),
            width: u32_at(16),
            height: u32_at(20),
            stride: u32_at(24),
            offset: u32_at(28),
            size: u64_at(32),
            modifier: u64_at(40),
            fourcc: u32_at(48),
            coded_width: u32_at(52),
            coded_height: u32_at(56),
        })
    }
}

/// What the engine did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckStatus {
    /// Copied into the engine's own texture: CEF may reuse the buffer.
    Copied,
    /// Not taken (the compositor isn't running yet, or the frame was bad); carry on.
    Dropped,
    /// The engine can't take GPU frames at all: paint on the CPU instead.
    Refused,
}

impl AckStatus {
    fn code(self) -> u32 {
        match self {
            Self::Copied => 1,
            Self::Dropped => 2,
            Self::Refused => 3,
        }
    }

    fn from_code(c: u32) -> io::Result<Self> {
        match c {
            1 => Ok(Self::Copied),
            2 => Ok(Self::Dropped),
            3 => Ok(Self::Refused),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ack status {c}"),
            )),
        }
    }
}

fn encode_ack(frame: u64, status: AckStatus) -> [u8; ACK_LEN] {
    let mut b = [0u8; ACK_LEN];
    b[0..8].copy_from_slice(&frame.to_le_bytes());
    b[8..12].copy_from_slice(&status.code().to_le_bytes());
    b
}

fn decode_ack(b: &[u8; ACK_LEN]) -> io::Result<(u64, AckStatus)> {
    let frame = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let status = AckStatus::from_code(u32::from_le_bytes(b[8..12].try_into().unwrap()))?;
    Ok((frame, status))
}

fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[cfg(target_os = "linux")]
const SEND_FLAGS: SendFlags = SendFlags::NOSIGNAL;
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: SendFlags = SendFlags::empty();
#[cfg(target_os = "linux")]
const RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const RECV_FLAGS: RecvFlags = RecvFlags::empty();

/// Send `frame` with `fd` attached.
fn send_frame(sock: &UnixStream, frame: &GpuFrame, fd: BorrowedFd<'_>) -> io::Result<()> {
    let bytes = frame.encode();
    let fds = [fd];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut cmsg = SendAncillaryBuffer::new(&mut space);
    if !cmsg.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("no room for the fd"));
    }
    let n = loop {
        match rustix::net::sendmsg(sock, &[IoSlice::new(&bytes)], &mut cmsg, SEND_FLAGS) {
            Ok(n) => break n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    };
    // A stream socket may take part of a message; the fd went with the first byte.
    if n < bytes.len() {
        (&*sock).write_all(&bytes[n..])?;
    }
    Ok(())
}

/// The helper's end of one view's link.
#[derive(Debug)]
pub struct GpuSender {
    sock: UnixStream,
    next: u64,
    /// An ack read in part when a wait ran out: the rest comes first next time.
    ack: [u8; ACK_LEN],
    have: usize,
}

impl GpuSender {
    /// Connect to the engine's socket for one view.
    pub fn connect(path: &Path) -> io::Result<Self> {
        UnixStream::connect(path).map(Self::new)
    }

    pub fn new(sock: UnixStream) -> Self {
        Self {
            sock,
            next: 0,
            ack: [0; ACK_LEN],
            have: 0,
        }
    }

    /// Send a frame (its number is filled in here) with `fd`, and wait up to `timeout` for
    /// the engine to finish with it. `Ok(None)`: no ack in time, so the frame is dropped (the
    /// engine may still be reading the buffer as CEF reuses it: a torn frame at worst).
    pub fn send(
        &mut self,
        mut frame: GpuFrame,
        fd: BorrowedFd<'_>,
        timeout: Duration,
    ) -> io::Result<Option<AckStatus>> {
        self.next += 1;
        frame.frame = self.next;
        send_frame(&self.sock, &frame, fd)?;
        self.wait(self.next, timeout)
    }

    /// The ack for `frame`, skipping acks for frames already given up on.
    fn wait(&mut self, frame: u64, timeout: Duration) -> io::Result<Option<AckStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            while self.have < ACK_LEN {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                // macOS refuses a new read timeout (EINVAL) once the engine has closed its
                // end, though acks it sent before closing are still queued. The read below
                // can't block then: it gets those acks, or EOF.
                match self.sock.set_read_timeout(Some(left)) {
                    Err(e) if e.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => {
                    }
                    r => r?,
                }
                match self.sock.read(&mut self.ack[self.have..]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the engine closed the frame socket",
                        ));
                    }
                    Ok(n) => self.have += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if timed_out(&e) => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
            self.have = 0;
            let (n, status) = decode_ack(&self.ack)?;
            if n == frame {
                return Ok(Some(status));
            }
            // An ack for an earlier frame that timed out: skip it.
        }
    }
}

/// What [`GpuReceiver::recv`] got.
#[derive(Debug)]
pub enum Received {
    Frame(GpuFrame, OwnedFd),
    /// Nothing within the socket's read timeout.
    Idle,
    /// The helper closed its end.
    Closed,
}

/// The engine's end of one view's link.
#[derive(Debug)]
pub struct GpuReceiver {
    sock: UnixStream,
}

impl GpuReceiver {
    /// Waits for frames at most `poll` before returning [`Received::Idle`].
    pub fn new(sock: UnixStream, poll: Duration) -> io::Result<Self> {
        sock.set_nonblocking(false)?;
        sock.set_read_timeout(Some(poll))?;
        Ok(Self { sock })
    }

    /// The next frame and its fd.
    pub fn recv(&self) -> io::Result<Received> {
        let mut buf = [0u8; FRAME_LEN];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut cmsg = RecvAncillaryBuffer::new(&mut space);
        let got = loop {
            match rustix::net::recvmsg(
                &self.sock,
                &mut [IoSliceMut::new(&mut buf)],
                &mut cmsg,
                RECV_FLAGS,
            ) {
                Ok(m) => break m.bytes,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => {
                    let e = io::Error::from(e);
                    return if timed_out(&e) {
                        Ok(Received::Idle)
                    } else {
                        Err(e)
                    };
                }
            }
        };
        if got == 0 {
            return Ok(Received::Closed);
        }
        let mut fd = None;
        for m in cmsg.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = m {
                // One fd per frame; any extra is closed as it drops.
                for f in fds {
                    fd.get_or_insert(f);
                }
            }
        }
        // The rest of a message a stream socket split: it's on its way, so wait for it.
        let mut have = got;
        let deadline = Instant::now() + Duration::from_secs(1);
        while have < FRAME_LEN {
            match (&self.sock).read(&mut buf[have..]) {
                Ok(0) => return Ok(Received::Closed),
                Ok(n) => have += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if timed_out(&e) && Instant::now() < deadline => {}
                Err(e) => return Err(e),
            }
        }
        let frame = GpuFrame::decode(&buf)?;
        let fd = fd.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "a GPU frame without its fd")
        })?;
        Ok(Received::Frame(frame, fd))
    }

    /// Tell the helper what became of `frame`.
    pub fn ack(&self, frame: u64, status: AckStatus) -> io::Result<()> {
        (&self.sock).write_all(&encode_ack(frame, status))
    }
}

/// Whether the helper should paint on the GPU, from `CASTWRIGHT_BROWSER_GPU` and `DISPLAY`:
/// `Err` says why not. CEF 158 only hands over shareable GPU buffers on X11 (the bench runs
/// it under Xwayland); headless and Wayland render on the GPU but can't allocate them.
pub fn helper_mode(asked: Option<&str>, display: Option<&str>) -> Result<(), &'static str> {
    if asked != Some("1") {
        return Err("not asked for");
    }
    if !cfg!(target_os = "linux") {
        return Err("GPU paint is Linux-only");
    }
    match display {
        Some(d) if !d.trim().is_empty() => Ok(()),
        _ => Err("DISPLAY isn't set, and CEF shares GPU buffers only under X11"),
    }
}

/// Whether a GPU-mode helper should give up on the GPU: a view has been open for
/// [`FIRST_PAINT_TIMEOUT`] and nothing has painted yet.
pub fn first_paint_overdue(first_open: Option<Instant>, painted: bool, now: Instant) -> bool {
    !painted && first_open.is_some_and(|t| now.duration_since(t) >= FIRST_PAINT_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;
    use std::os::fd::AsFd;

    fn frame() -> GpuFrame {
        GpuFrame {
            frame: 7,
            width: 1920,
            height: 1080,
            stride: 1920 * 4,
            offset: 0,
            size: 1920 * 1080 * 4,
            modifier: MOD_INVALID,
            fourcc: DRM_FORMAT_ARGB8888,
            coded_width: 1920,
            coded_height: 1080,
        }
    }

    #[test]
    fn a_frame_survives_the_wire() {
        let f = frame();
        assert_eq!(GpuFrame::decode(&f.encode()).unwrap(), f);
    }

    #[test]
    fn a_frame_from_something_else_is_refused() {
        let mut b = frame().encode();
        b[0] = b'X';
        assert!(GpuFrame::decode(&b).is_err());
        let mut b = frame().encode();
        b[4] = 9; // another version
        assert!(GpuFrame::decode(&b).is_err());
    }

    #[test]
    fn acks_survive_the_wire() {
        for s in [AckStatus::Copied, AckStatus::Dropped, AckStatus::Refused] {
            assert_eq!(decode_ack(&encode_ack(42, s)).unwrap(), (42, s));
        }
        let mut b = encode_ack(1, AckStatus::Copied);
        b[8] = 0;
        assert!(decode_ack(&b).is_err());
    }

    #[test]
    fn an_implicit_modifier_is_its_own_layout_never_taken_as_linear() {
        assert_eq!(buffer_layout(MOD_LINEAR), Some(BufferLayout::Linear));
        // The bench's scrambled frames came from reading these as linear.
        assert_eq!(buffer_layout(MOD_INVALID), Some(BufferLayout::Implicit));
        // AMD_FMT_MOD with DCC, say.
        assert_eq!(buffer_layout(0x0200_0000_0000_1234), None);
    }

    #[test]
    fn cef_bgra_is_drm_argb8888() {
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
    }

    /// A file whose contents prove which buffer arrived.
    fn buffer(contents: &[u8]) -> std::fs::File {
        let path = std::env::temp_dir().join(format!(
            "cw-gpu-frame-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        f.write_all(contents).unwrap();
        f
    }

    /// The next frame, polling through idle spells: a thread that starts before the sender
    /// can see a poll or two go by on a busy machine.
    fn next_frame(rx: &GpuReceiver) -> (GpuFrame, OwnedFd) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv().unwrap() {
                Received::Frame(f, fd) => return (f, fd),
                Received::Idle if Instant::now() < deadline => {}
                other => panic!("no frame: {other:?}"),
            }
        }
    }

    #[test]
    fn a_frame_and_its_fd_cross_and_the_ack_comes_back() {
        let (helper, engine) = UnixStream::pair().unwrap();
        let rx = GpuReceiver::new(engine, Duration::from_millis(50)).unwrap();
        let engine = std::thread::spawn(move || {
            let (f, fd) = next_frame(&rx);
            // The buffer is readable through the fd we got: it's the same file.
            let mut file = std::fs::File::from(fd);
            file.rewind().unwrap();
            let mut s = String::new();
            file.read_to_string(&mut s).unwrap();
            rx.ack(f.frame, AckStatus::Copied).unwrap();
            (f, s)
        });
        let file = buffer(b"pixels");
        let mut tx = GpuSender::new(helper);
        let status = tx
            .send(frame(), file.as_fd(), Duration::from_secs(5))
            .unwrap();
        assert_eq!(status, Some(AckStatus::Copied));
        let (got, contents) = engine.join().unwrap();
        assert_eq!(contents, "pixels");
        assert_eq!(
            got,
            GpuFrame {
                frame: 1,
                ..frame()
            }
        );
    }

    #[test]
    fn a_late_ack_drops_the_frame_and_is_skipped_next_time() {
        let (helper, engine) = UnixStream::pair().unwrap();
        let rx = GpuReceiver::new(engine, Duration::from_millis(50)).unwrap();
        let file = buffer(b"x");
        let mut tx = GpuSender::new(helper);
        let t0 = Instant::now();
        // Nobody acks frame 1: the helper gives up after the timeout.
        let status = tx
            .send(frame(), file.as_fd(), Duration::from_millis(100))
            .unwrap();
        assert_eq!(status, None);
        assert!(t0.elapsed() >= Duration::from_millis(100));
        assert!(t0.elapsed() < Duration::from_secs(2));
        let Received::Frame(f1, _) = rx.recv().unwrap() else {
            panic!("no frame 1")
        };
        // The engine acks frame 1 late, then frame 2 on time: frame 2's ack is the one seen.
        rx.ack(f1.frame, AckStatus::Copied).unwrap();
        let engine = std::thread::spawn(move || {
            let (f2, _) = next_frame(&rx);
            rx.ack(f2.frame, AckStatus::Refused).unwrap();
            f2.frame
        });
        let status = tx
            .send(frame(), file.as_fd(), Duration::from_secs(5))
            .unwrap();
        assert_eq!(status, Some(AckStatus::Refused));
        assert_eq!(engine.join().unwrap(), 2);
    }

    #[test]
    fn an_ack_sent_just_before_the_engine_goes_is_still_seen() {
        let (helper, engine) = UnixStream::pair().unwrap();
        let rx = GpuReceiver::new(engine, Duration::from_millis(50)).unwrap();
        let file = buffer(b"x");
        let mut tx = GpuSender::new(helper);
        assert_eq!(
            tx.send(frame(), file.as_fd(), Duration::from_millis(10))
                .unwrap(),
            None
        );
        let Received::Frame(f, _) = rx.recv().unwrap() else {
            panic!("no frame")
        };
        // The engine acks and closes before the helper looks: macOS then refuses the read
        // timeout, and the ack must still be read rather than that taken as an error.
        rx.ack(f.frame, AckStatus::Copied).unwrap();
        drop(rx);
        assert_eq!(
            tx.wait(f.frame, Duration::from_secs(5)).unwrap(),
            Some(AckStatus::Copied)
        );
        let gone = tx.wait(f.frame + 1, Duration::from_secs(5)).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_receiver_idles_then_sees_the_helper_go() {
        let (helper, engine) = UnixStream::pair().unwrap();
        let rx = GpuReceiver::new(engine, Duration::from_millis(20)).unwrap();
        assert!(matches!(rx.recv().unwrap(), Received::Idle));
        drop(helper);
        assert!(matches!(rx.recv().unwrap(), Received::Closed));
    }

    #[test]
    fn a_sender_sees_the_engine_go() {
        let (helper, engine) = UnixStream::pair().unwrap();
        drop(engine);
        let file = buffer(b"x");
        let mut tx = GpuSender::new(helper);
        assert!(
            tx.send(frame(), file.as_fd(), Duration::from_millis(100))
                .is_err()
        );
    }

    #[test]
    fn gpu_mode_needs_asking_and_an_x_display() {
        assert_eq!(helper_mode(None, Some(":0")), Err("not asked for"));
        assert_eq!(helper_mode(Some("0"), Some(":0")), Err("not asked for"));
        if cfg!(target_os = "linux") {
            assert_eq!(helper_mode(Some("1"), Some(":0")), Ok(()));
            assert!(helper_mode(Some("1"), None).is_err());
            assert!(helper_mode(Some("1"), Some("")).is_err());
        } else {
            assert!(helper_mode(Some("1"), Some(":0")).is_err());
        }
    }

    #[test]
    fn the_gpu_is_given_up_on_only_when_nothing_paints_in_time() {
        let t0 = Instant::now();
        let later = t0 + FIRST_PAINT_TIMEOUT;
        assert!(!first_paint_overdue(None, false, later)); // no view yet
        assert!(!first_paint_overdue(
            Some(t0),
            false,
            t0 + Duration::from_secs(1)
        ));
        assert!(first_paint_overdue(Some(t0), false, later));
        assert!(!first_paint_overdue(Some(t0), true, later));
    }
}

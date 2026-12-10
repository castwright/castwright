// SPDX-License-Identifier: AGPL-3.0-or-later
//! How a source host's frames reach the engine, per OS (#353, R17, R18). Two pieces:
//!
//! - a [`Channel`]: whole messages ([`Message`]) each way, and an OS handle riding along
//!   with one when there's memory to share (a DMA-BUF, a ring's shared memory);
//! - [`SharedMemory`]: the ring a host copies system-memory frames into, made by the host,
//!   mapped by both.
//!
//! Handles are [`OwnedHandle`] / [`BorrowedHandle`]: `OwnedFd` / `BorrowedFd` on Unix,
//! the Windows `OwnedHandle` / `BorrowedHandle` there. The wire format ([`super::wire`]) is the
//! same everywhere; only how bytes and handles cross differs.
//!
//! | | channel | shared memory |
//! |---|---|---|
//! | Linux | `SOCK_SEQPACKET` socketpair, `SCM_RIGHTS` ([`Socket`]) | memfd ([`Memory`]) |
//! | macOS | `SOCK_STREAM` socketpair with length-prefixed messages, `SCM_RIGHTS` ([`Socket`]) | POSIX shm, unlinked at once ([`Memory`]) |
//! | Windows | Phase 4: a message-mode named pipe, handles duplicated into the host | Phase 4: pagefile-backed section |

use std::io;

use super::wire::Message;

#[cfg(unix)]
pub use std::os::fd::{BorrowedFd as BorrowedHandle, OwnedFd as OwnedHandle};
#[cfg(windows)]
pub use std::os::windows::io::{BorrowedHandle, OwnedHandle};

/// One end of the link between the engine and a source host.
pub trait Channel: Send + Sync + Sized {
    /// Both ends of a new link: the engine keeps one and hands the other to the host.
    fn pair() -> io::Result<(Self, Self)>;
    /// Send `m`, with `handle` riding along (the receiver gets its own copy).
    fn send(&self, m: &Message, handle: Option<BorrowedHandle<'_>>) -> io::Result<()>;
    /// The next message and any handle that came with it, read into `buf`; `Ok(None)` once
    /// the other end has gone. A message longer than `buf` is an error.
    fn recv(&self, buf: &mut [u8]) -> io::Result<Option<(Message, Option<OwnedHandle>)>>;
    /// Stop both directions: the other end reads end-of-file.
    fn shutdown(&self);
}

/// Shared memory mapped into this process, unmapped on drop.
pub trait SharedMemory: Send + Sync + Sized {
    /// New memory of `len` bytes, mapped writable, and the handle to send to the other side.
    fn create(len: usize) -> io::Result<(OwnedHandle, Self)>;
    /// Map `len` bytes of memory the other side made.
    fn map(handle: BorrowedHandle<'_>, len: usize, writable: bool) -> io::Result<Self>;
    /// The first byte. Valid for [`Self::len`] bytes while `self` lives.
    fn as_ptr(&self) -> *mut u8;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(target_os = "linux")]
pub use linux::{Memory, Socket};
#[cfg(target_os = "macos")]
pub use macos::{Memory, Socket};

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux {
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

    use super::{Channel, SharedMemory};
    use crate::host::wire::Message;

    /// A `SOCK_SEQPACKET` Unix socket: one read is one whole message, and an fd rides along
    /// with `SCM_RIGHTS`.
    #[derive(Debug)]
    pub struct Socket(OwnedFd);

    impl AsFd for Socket {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    impl AsRawFd for Socket {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl Socket {
        /// The socket on an fd this process was started with (the source host's fd 3).
        ///
        /// # Safety
        /// `fd` must be an open socket that nothing else owns.
        pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
            // SAFETY: the caller's promise.
            Self(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    impl Channel for Socket {
        fn pair() -> io::Result<(Self, Self)> {
            let mut sv = [0; 2];
            // SAFETY: `sv` has room for the two fds socketpair writes.
            let r = unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    sv.as_mut_ptr(),
                )
            };
            if r != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: socketpair succeeded, so both fds are open and ours alone.
            Ok(unsafe {
                (
                    Self(OwnedFd::from_raw_fd(sv[0])),
                    Self(OwnedFd::from_raw_fd(sv[1])),
                )
            })
        }

        fn send(&self, m: &Message, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
            let bytes = m.encode();
            let mut iov = libc::iovec {
                iov_base: bytes.as_ptr() as *mut libc::c_void,
                iov_len: bytes.len(),
            };
            let mut cbuf = [0u64; 4];
            // SAFETY: a zeroed msghdr is a valid empty one; every pointer set below outlives
            // the call.
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            if let Some(fd) = fd {
                // SAFETY: `cbuf` (32 bytes, 8-aligned) holds one SCM_RIGHTS header and one fd.
                unsafe {
                    hdr.msg_control = cbuf.as_mut_ptr().cast();
                    hdr.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
                    let c = libc::CMSG_FIRSTHDR(&hdr);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
                    std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
                }
            }
            // SAFETY: `hdr` describes valid buffers for the duration of the call.
            let r = unsafe { libc::sendmsg(self.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn recv(&self, buf: &mut [u8]) -> io::Result<Option<(Message, Option<OwnedFd>)>> {
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut cbuf = [0u64; 4];
            // SAFETY: as in `send`.
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            hdr.msg_control = cbuf.as_mut_ptr().cast();
            hdr.msg_controllen = size_of_val(&cbuf);
            let n = loop {
                // SAFETY: `hdr` describes `buf` and `cbuf`, both live for the call.
                let r =
                    unsafe { libc::recvmsg(self.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
                if r >= 0 {
                    break r as usize;
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            };
            if n == 0 {
                return Ok(None);
            }
            let mut fd = None;
            // SAFETY: the kernel filled the control buffer; an SCM_RIGHTS entry holds an fd
            // now ours.
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&hdr);
                if !c.is_null()
                    && (*c).cmsg_level == libc::SOL_SOCKET
                    && (*c).cmsg_type == libc::SCM_RIGHTS
                {
                    let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>());
                    fd = Some(OwnedFd::from_raw_fd(raw));
                }
            }
            if hdr.msg_flags & libc::MSG_TRUNC != 0 {
                return Err(io::Error::other(format!(
                    "a message longer than {} bytes",
                    buf.len()
                )));
            }
            let m = Message::decode(&buf[..n]).map_err(io::Error::other)?;
            Ok(Some((m, fd)))
        }

        fn shutdown(&self) {
            // SAFETY: shutting down a socket we hold.
            unsafe { libc::shutdown(self.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }

    /// A shared mapping of a memfd.
    #[derive(Debug)]
    pub struct Memory {
        base: *mut u8,
        len: usize,
    }

    // SAFETY: the mapping is plain shared memory; who writes which slot when is the ring
    // protocol's business (the host writes only slots the engine has released).
    unsafe impl Send for Memory {}
    unsafe impl Sync for Memory {}

    impl SharedMemory for Memory {
        fn create(len: usize) -> io::Result<(OwnedFd, Self)> {
            // SAFETY: a nul-terminated name; the result is checked.
            let fd =
                unsafe { libc::memfd_create(c"castwright-frames".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: memfd_create returned a fresh fd.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: sizing a memfd we own.
            if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let map = Self::map(fd.as_fd(), len, true)?;
            Ok((fd, map))
        }

        fn map(fd: BorrowedFd<'_>, len: usize, writable: bool) -> io::Result<Self> {
            let prot = if writable {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                libc::PROT_READ
            };
            // SAFETY: mapping `len` bytes of an fd we hold; the result is checked.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                base: base.cast(),
                len,
            })
        }

        fn as_ptr(&self) -> *mut u8 {
            self.base
        }

        fn len(&self) -> usize {
            self.len
        }
    }

    impl Drop for Memory {
        fn drop(&mut self) {
            // SAFETY: `base`/`len` are the mapping made in `map`, unmapped once.
            unsafe { libc::munmap(self.base.cast(), self.len) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host::wire::{Header, Kind};

        #[test]
        fn a_message_and_its_fd_cross_the_socket() {
            let (a, b) = Socket::pair().unwrap();
            let (fd, mem) = Memory::create(4096).unwrap();
            // SAFETY: the mapping is 4096 bytes and writable.
            unsafe { mem.as_ptr().write(42) };
            let mut h = Header::new(Kind::Ring);
            h.id = 4;
            h.size = 1024;
            a.send(&Message::new(h), Some(fd.as_fd())).unwrap();
            let mut buf = vec![0; crate::host::wire::MAX_MESSAGE];
            let (m, got) = b.recv(&mut buf).unwrap().unwrap();
            assert_eq!(m.header.kind, Kind::Ring);
            assert_eq!((m.header.id, m.header.size), (4, 1024));
            let theirs = Memory::map(got.unwrap().as_fd(), 4096, false).unwrap();
            // SAFETY: mapped for 4096 bytes.
            assert_eq!(unsafe { theirs.as_ptr().read() }, 42, "the same memory");
            a.shutdown();
            assert!(b.recv(&mut buf).unwrap().is_none(), "end-of-file");
        }
    }
}

/// macOS has no `SOCK_SEQPACKET` for Unix sockets and no memfd. A stream socket carries each
/// message behind its length (one writer at a time), the fd riding on the first byte; shared
/// memory is a POSIX shm object unlinked as soon as it's open, so only fds keep it alive.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{Channel, SharedMemory};
    use crate::host::wire::Message;

    /// A Unix stream socket with length-prefixed messages.
    #[derive(Debug)]
    pub struct Socket {
        fd: OwnedFd,
        /// Whole messages: one sender at a time.
        write: Mutex<()>,
    }

    impl AsFd for Socket {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }
    }

    impl AsRawFd for Socket {
        fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(r)
        }
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: plain fcntl on an fd we own.
        unsafe { cvt(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC)) }.map(drop)
    }

    impl Socket {
        /// The socket on an fd this process was started with (the source host's fd 3).
        ///
        /// # Safety
        /// `fd` must be an open socket that nothing else owns.
        pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
            Self {
                // SAFETY: the caller's promise.
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                write: Mutex::new(()),
            }
        }

        fn sendmsg(&self, bytes: &[u8], fd: Option<BorrowedFd<'_>>) -> io::Result<usize> {
            let mut iov = libc::iovec {
                iov_base: bytes.as_ptr() as *mut libc::c_void,
                iov_len: bytes.len(),
            };
            let mut cbuf = [0u64; 4];
            // SAFETY: a zeroed msghdr is a valid empty one; every pointer set below outlives
            // the call.
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            if let Some(fd) = fd {
                // SAFETY: `cbuf` (32 bytes, 8-aligned) holds one SCM_RIGHTS header and one fd.
                unsafe {
                    hdr.msg_control = cbuf.as_mut_ptr().cast();
                    hdr.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
                    let c = libc::CMSG_FIRSTHDR(&hdr);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
                    std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
                }
            }
            loop {
                // SAFETY: `hdr` describes valid buffers for the duration of the call.
                let r = unsafe { libc::sendmsg(self.as_raw_fd(), &hdr, 0) };
                if r >= 0 {
                    return Ok(r as usize);
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }

        /// Fill `buf` completely, keeping an fd that comes with it. `Ok(false)` on end-of-file
        /// before the first byte.
        fn read_exact(&self, buf: &mut [u8], fd: &mut Option<OwnedFd>) -> io::Result<bool> {
            let mut at = 0;
            while at < buf.len() {
                let mut iov = libc::iovec {
                    iov_base: buf[at..].as_mut_ptr().cast(),
                    iov_len: buf.len() - at,
                };
                let mut cbuf = [0u64; 4];
                // SAFETY: as in `sendmsg`.
                let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
                hdr.msg_iov = &mut iov;
                hdr.msg_iovlen = 1;
                hdr.msg_control = cbuf.as_mut_ptr().cast();
                hdr.msg_controllen = size_of_val(&cbuf) as _;
                // SAFETY: `hdr` describes live buffers for the call.
                let r = unsafe { libc::recvmsg(self.as_raw_fd(), &mut hdr, 0) };
                if r < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                if r == 0 {
                    if at == 0 {
                        return Ok(false);
                    }
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                // SAFETY: the kernel filled the control buffer; an SCM_RIGHTS entry holds an
                // fd now ours.
                unsafe {
                    let c = libc::CMSG_FIRSTHDR(&hdr);
                    if !c.is_null()
                        && (*c).cmsg_level == libc::SOL_SOCKET
                        && (*c).cmsg_type == libc::SCM_RIGHTS
                    {
                        let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>());
                        let owned = OwnedFd::from_raw_fd(raw);
                        set_cloexec(owned.as_raw_fd())?;
                        *fd = Some(owned);
                    }
                }
                at += r as usize;
            }
            Ok(true)
        }
    }

    impl Channel for Socket {
        fn pair() -> io::Result<(Self, Self)> {
            let mut sv = [0; 2];
            // SAFETY: `sv` has room for the two fds socketpair writes.
            unsafe {
                cvt(libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM,
                    0,
                    sv.as_mut_ptr(),
                ))
            }?;
            // SAFETY: socketpair succeeded, so both fds are open and ours alone.
            let (a, b) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
            for s in [&a, &b] {
                set_cloexec(s.as_raw_fd())?;
                let one: libc::c_int = 1;
                // SAFETY: setting an int option on a socket we own. No SIGPIPE when the other
                // end has gone: the write fails with EPIPE instead.
                unsafe {
                    cvt(libc::setsockopt(
                        s.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_NOSIGPIPE,
                        (&one as *const libc::c_int).cast(),
                        size_of::<libc::c_int>() as libc::socklen_t,
                    ))?;
                }
                // Room for a few whole messages each way (the default is 8 KiB), so a host
                // rarely waits on the engine mid-message.
                let room = BUFFER as libc::c_int;
                for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
                    // SAFETY: as above.
                    unsafe {
                        cvt(libc::setsockopt(
                            s.as_raw_fd(),
                            libc::SOL_SOCKET,
                            opt,
                            (&room as *const libc::c_int).cast(),
                            size_of::<libc::c_int>() as libc::socklen_t,
                        ))?;
                    }
                }
            }
            let wrap = |fd| Self {
                fd,
                write: Mutex::new(()),
            };
            Ok((wrap(a), wrap(b)))
        }

        fn send(&self, m: &Message, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
            let body = m.encode();
            let mut bytes = Vec::with_capacity(4 + body.len());
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
            let _one = self.write.lock().unwrap();
            let mut at = self.sendmsg(&bytes, fd)?;
            while at < bytes.len() {
                at += self.sendmsg(&bytes[at..], None)?;
            }
            Ok(())
        }

        fn recv(&self, buf: &mut [u8]) -> io::Result<Option<(Message, Option<OwnedFd>)>> {
            let mut fd = None;
            let mut len = [0u8; 4];
            if !self.read_exact(&mut len, &mut fd)? {
                return Ok(None);
            }
            let n = u32::from_le_bytes(len) as usize;
            if n > buf.len() {
                return Err(io::Error::other(format!(
                    "a message longer than {} bytes",
                    buf.len()
                )));
            }
            if !self.read_exact(&mut buf[..n], &mut fd)? && n > 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let m = Message::decode(&buf[..n]).map_err(io::Error::other)?;
            Ok(Some((m, fd)))
        }

        fn shutdown(&self) {
            // SAFETY: shutting down a socket we hold.
            unsafe { libc::shutdown(self.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }

    /// A shared mapping of a POSIX shm object.
    #[derive(Debug)]
    pub struct Memory {
        base: *mut u8,
        len: usize,
    }

    // SAFETY: as Linux's: plain shared memory, slots handed over by the ring protocol.
    unsafe impl Send for Memory {}
    unsafe impl Sync for Memory {}

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// Socket buffer each way: four of the largest messages.
    const BUFFER: usize = 4 * crate::host::wire::MAX_MESSAGE;

    impl SharedMemory for Memory {
        fn create(len: usize) -> io::Result<(OwnedFd, Self)> {
            // A unique name (shm names are at most 31 bytes on macOS), unlinked straight away.
            let name = format!(
                "/cw{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let cname = std::ffi::CString::new(name).map_err(io::Error::other)?;
            // SAFETY: a nul-terminated name; the result is checked.
            let raw = unsafe {
                libc::shm_open(
                    cname.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600 as libc::c_uint,
                )
            };
            let raw = cvt(raw)?;
            // SAFETY: shm_open returned a fresh fd.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: removing the name we just made; the fd keeps the object.
            unsafe { libc::shm_unlink(cname.as_ptr()) };
            set_cloexec(fd.as_raw_fd())?;
            // SAFETY: sizing an shm object we own (once: macOS can't resize it later).
            unsafe { cvt(libc::ftruncate(fd.as_raw_fd(), len as libc::off_t)) }?;
            let map = Self::map(fd.as_fd(), len, true)?;
            Ok((fd, map))
        }

        fn map(fd: BorrowedFd<'_>, len: usize, writable: bool) -> io::Result<Self> {
            let prot = if writable {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                libc::PROT_READ
            };
            // SAFETY: mapping `len` bytes of an fd we hold; the result is checked.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                base: base.cast(),
                len,
            })
        }

        fn as_ptr(&self) -> *mut u8 {
            self.base
        }

        fn len(&self) -> usize {
            self.len
        }
    }

    impl Drop for Memory {
        fn drop(&mut self) {
            // SAFETY: `base`/`len` are the mapping made in `map`, unmapped once.
            unsafe { libc::munmap(self.base.cast(), self.len) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host::wire::{Header, Kind, MAX_MESSAGE};

        #[test]
        fn messages_and_fds_cross_and_stay_whole() {
            let (a, b) = Socket::pair().unwrap();
            let (fd, mem) = Memory::create(1 << 20).unwrap();
            // SAFETY: the mapping is 1 MiB and writable.
            unsafe { mem.as_ptr().add(1000).write(42) };
            // A ring, then twenty of the largest messages, then a small one, sent from another
            // thread as a host does: each comes out whole and in order.
            let big = vec![7u8; MAX_MESSAGE - crate::host::wire::HEADER];
            let sent = big.clone();
            let a = std::sync::Arc::new(a);
            let writer = a.clone();
            let t = std::thread::spawn(move || {
                let mut h = Header::new(Kind::Ring);
                h.id = 4;
                h.size = 1 << 18;
                writer.send(&Message::new(h), Some(fd.as_fd())).unwrap();
                for _ in 0..20 {
                    let m = Message::with_payload(Kind::Audio, sent.clone());
                    writer.send(&m, None).unwrap();
                }
                let m = Message::with_payload(Kind::Token, "t");
                writer.send(&m, None).unwrap();
            });
            let mut buf = vec![0; MAX_MESSAGE];
            let (m, got) = b.recv(&mut buf).unwrap().unwrap();
            assert_eq!((m.header.kind, m.header.id), (Kind::Ring, 4));
            let theirs = Memory::map(got.unwrap().as_fd(), 1 << 20, false).unwrap();
            // SAFETY: mapped for 1 MiB.
            assert_eq!(unsafe { theirs.as_ptr().add(1000).read() }, 42);
            for _ in 0..20 {
                let (m, got) = b.recv(&mut buf).unwrap().unwrap();
                assert!(got.is_none());
                assert_eq!(m.payload, big);
            }
            let (m, _) = b.recv(&mut buf).unwrap().unwrap();
            assert_eq!(m.payload, b"t");
            t.join().unwrap();
            a.shutdown();
            assert!(b.recv(&mut buf).unwrap().is_none(), "end-of-file");
        }
    }
}

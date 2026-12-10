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
//! | macOS | Phase 3 (#355) | Phase 3 (#355) |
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

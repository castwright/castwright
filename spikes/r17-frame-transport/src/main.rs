// SPDX-License-Identifier: AGPL-3.0-or-later
//! R17 spike (castwright/castwright#113): what does it cost to move a source's frames from a
//! child process to the engine, and what happens when the child dies holding a buffer?
//!
//! One binary, two roles. `parent` (the engine side) spawns `child` (a source host) and reads
//! frames from it over a `SOCK_SEQPACKET` socket:
//!
//! - **DMA-BUF kinds** (`mevo`: VA HEVC decode 1080p30, `pixy`: VA MJPEG decode 720p30): each
//!   decoder buffer's fd crosses once with `SCM_RIGHTS`; after that a frame is a small
//!   descriptor naming the buffer. The parent imports each buffer into Vulkan once and hands
//!   the previous frame back (`Release`) when the next one lands. The child keeps the
//!   `gst::Sample` alive until then, so the decoder can't reuse a buffer the engine is reading.
//! - **CPU kinds** (`cpu1080`: `videotestsrc` BGRA 1080p30, `cpu720`: the PIXY decoded by
//!   `jpegdec` to BGRA 720p30): a memfd ring of slots, sent once. The child copies each frame
//!   into a free slot; the parent uploads it to a texture (what the compositor would do).
//!
//! `--kill-at S` SIGKILLs the child at S seconds while the parent holds a frame, then checks the
//! held frame is still readable, drops it, watches VRAM, and respawns the child.

use std::collections::HashMap;
use std::io::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_allocators as gst_alloc;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use wgpu::hal::api::Vulkan;

const DRM_MOD_LINEAR: u64 = 0;
const CHILD_FD: RawFd = 3;
/// Frames the child lets the parent hold at once. More are dropped at the child.
const MAX_INFLIGHT: usize = 3;
const RING_SLOTS: u32 = 4;
const PIXY: &str = "/dev/v4l/by-id/usb-EMEET_EMEET_PIXY_A260422000502799-video-index0";

// ---------------------------------------------------------------------------------------------
// Wire format

const K_DMABUF: u32 = 1;
const K_SHM: u32 = 2;
const K_RING: u32 = 3;
const K_RELEASE: u32 = 4;

/// One message either way. Fixed size, so a `SOCK_SEQPACKET` read is always one whole message.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Msg {
    kind: u32,
    /// Buffer id (DMA-BUF), slot (SHM), slot count (RING), or the id/slot released.
    id: u32,
    seq: u64,
    /// CLOCK_MONOTONIC when the child had the frame, in ns.
    t_ready: u64,
    w: u32,
    h: u32,
    offsets: [u32; 2],
    strides: [u32; 2],
    /// DMA-BUF: the buffer size. RING: the slot size.
    size: u64,
}

fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn send_msg(sock: BorrowedFd, m: &Msg, fd: Option<BorrowedFd>) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: m as *const Msg as *mut libc::c_void,
        iov_len: size_of::<Msg>(),
    };
    let mut cbuf = [0u8; 64];
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    if let Some(fd) = fd {
        let space = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as usize;
        hdr.msg_control = cbuf.as_mut_ptr().cast();
        hdr.msg_controllen = space;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&hdr);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
        }
    }
    let r = unsafe { libc::sendmsg(sock.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `Ok(None)` when the peer has gone.
fn recv_msg(sock: BorrowedFd) -> std::io::Result<Option<(Msg, Option<OwnedFd>)>> {
    let mut m = Msg::default();
    let mut iov = libc::iovec {
        iov_base: (&mut m as *mut Msg).cast(),
        iov_len: size_of::<Msg>(),
    };
    let mut cbuf = [0u8; 64];
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cbuf.as_mut_ptr().cast();
    hdr.msg_controllen = cbuf.len();
    let r = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if r == 0 {
        return Ok(None);
    }
    let mut fd = None;
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&hdr);
        if !c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS {
            let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>());
            fd = Some(OwnedFd::from_raw_fd(raw));
        }
    }
    Ok(Some((m, fd)))
}

fn inode(fd: BorrowedFd) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
    st.st_ino
}

/// Waits for the producer's writes to a DMA-BUF (its implicit fence).
fn wait_written(fd: BorrowedFd) {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 100) };
}

/// CPU seconds (user + system) of a process, from /proc.
fn cpu_secs(pid: u32) -> f64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let rest = s.rsplit(')').next().unwrap_or("");
    let f: Vec<&str> = rest.split_whitespace().collect();
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let u: f64 = f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let k: f64 = f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    (u + k) / tick
}

fn vram_mib() -> u64 {
    std::fs::read_to_string("/sys/class/drm/card1/device/mem_info_vram_used")
        .or_else(|_| std::fs::read_to_string("/sys/class/drm/card0/device/mem_info_vram_used"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
        / (1 << 20)
}

fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Child: a source host

fn source_desc(kind: &str) -> Result<(String, bool)> {
    let dmabuf = "video/x-raw(memory:DMABuf),format=DMA_DRM";
    let sink = "appsink name=sink max-buffers=1 drop=true sync=false";
    Ok(match kind {
        "mevo" => (
            format!(
                "udpsrc uri=udp://127.0.0.1:4202 buffer-size=4194304 ! queue max-size-buffers=0 \
                 max-size-bytes=0 max-size-time=1000000000 leaky=downstream ! tsdemux name=demux \
                 demux. ! queue max-size-time=500000000 ! h265parse ! vah265dec ! {dmabuf} ! {sink}"
            ),
            true,
        ),
        "pixy" => (
            format!(
                "v4l2src device={PIXY} do-timestamp=true ! image/jpeg,width=1280,height=720,\
                 framerate=30/1 ! jpegparse ! vajpegdec ! {dmabuf} ! {sink}"
            ),
            true,
        ),
        "cpu1080" => (
            format!(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,format=BGRA,width=1920,\
                 height=1080,framerate=30/1 ! {sink}"
            ),
            false,
        ),
        "cpu720" => (
            format!(
                "v4l2src device={PIXY} do-timestamp=true ! image/jpeg,width=1280,height=720,\
                 framerate=30/1 ! jpegdec ! videoconvert ! video/x-raw,format=BGRA ! {sink}"
            ),
            false,
        ),
        x => bail!("unknown kind {x}"),
    })
}

#[derive(Default)]
struct ChildState {
    /// Decoder buffer inode → id.
    ids: HashMap<u64, u32>,
    /// What the parent holds: id → the sample keeping the buffer out of the decoder's pool.
    held: HashMap<u32, Option<gst::Sample>>,
    seq: u64,
    sent: u64,
    dropped: u64,
    fds_sent: u64,
    copy_ns: u64,
    send_ns: u64,
}

struct Ring {
    base: *mut u8,
    slot: usize,
    fd: OwnedFd,
}
unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

fn child(kind: &str) -> Result<()> {
    gst::init()?;
    let sock = unsafe { OwnedFd::from_raw_fd(CHILD_FD) };
    let sock = Arc::new(sock);
    let (desc, dmabuf) = source_desc(kind)?;
    let p = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let sink = p
        .by_name("sink")
        .context("sink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("appsink"))?;
    // The VA decoders export DMA-BUF only to a peer that takes VideoMeta [R16].
    sink.static_pad("sink").context("pad")?.add_probe(
        gst::PadProbeType::QUERY_DOWNSTREAM,
        |_, info| {
            if let Some(q) = info.query_mut()
                && let gst::QueryViewMut::Allocation(a) = q.view_mut()
            {
                a.add_allocation_meta::<gst_video::VideoMeta>(None);
            }
            gst::PadProbeReturn::Ok
        },
    );
    let st: Arc<Mutex<ChildState>> = Arc::default();
    let ring: Arc<Mutex<Option<Ring>>> = Arc::default();

    // Releases from the parent; EOF means the parent has gone, so we go too.
    {
        let st = st.clone();
        let sock = sock.clone();
        std::thread::spawn(move || {
            loop {
                match recv_msg(sock.as_fd()) {
                    Ok(Some((m, _))) if m.kind == K_RELEASE => {
                        st.lock().unwrap().held.remove(&m.id);
                    }
                    Ok(Some(_)) => {}
                    _ => {
                        let s = st.lock().unwrap();
                        eprintln!(
                            "CHILD sent={} dropped={} fds_sent={} copy_us_avg={:.0} send_us_avg={:.1}",
                            s.sent,
                            s.dropped,
                            s.fds_sent,
                            s.copy_ns as f64 / s.sent.max(1) as f64 / 1e3,
                            s.send_ns as f64 / s.sent.max(1) as f64 / 1e3
                        );
                        std::process::exit(0);
                    }
                }
            }
        });
    }

    let sock2 = sock.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let t_ready = now_ns();
                let r = if dmabuf {
                    send_dmabuf(sock2.as_fd(), &st, sample, t_ready)
                } else {
                    send_shm(sock2.as_fd(), &st, &ring, sample, t_ready)
                };
                if let Err(e) = r {
                    eprintln!("child: {e:#}");
                    std::process::exit(1);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    p.set_state(gst::State::Playing)?;
    let bus = p.bus().context("bus")?;
    for msg in bus.iter_timed(gst::ClockTime::NONE) {
        if let gst::MessageView::Error(e) = msg.view() {
            bail!("child pipeline: {} ({:?})", e.error(), e.debug());
        }
    }
    Ok(())
}

fn send_dmabuf(
    sock: BorrowedFd,
    st: &Mutex<ChildState>,
    sample: gst::Sample,
    t_ready: u64,
) -> Result<()> {
    let buf = sample.buffer().context("buffer")?;
    let info = gst_video::VideoInfoDmaDrm::from_caps(sample.caps().context("caps")?)?;
    anyhow::ensure!(
        info.modifier() == DRM_MOD_LINEAR,
        "modifier {:#x}",
        info.modifier()
    );
    let meta = buf.meta::<gst_video::VideoMeta>().context("video meta")?;
    let mem = buf.peek_memory(0);
    let dm = mem
        .downcast_memory_ref::<gst_alloc::DmaBufMemory>()
        .context("not dmabuf")?;
    let fd = unsafe { BorrowedFd::borrow_raw(dm.fd()) };
    let ino = inode(fd);
    let mut s = st.lock().unwrap();
    s.seq += 1;
    let n = s.ids.len() as u32;
    let (id, new) = match s.ids.get(&ino) {
        Some(&id) => (id, false),
        None => {
            s.ids.insert(ino, n);
            (n, true)
        }
    };
    if s.held.len() >= MAX_INFLIGHT || s.held.contains_key(&id) {
        s.dropped += 1;
        if new {
            s.ids.remove(&ino);
        }
        return Ok(());
    }
    let m = Msg {
        kind: K_DMABUF,
        id,
        seq: s.seq,
        t_ready,
        w: info.width(),
        h: info.height(),
        offsets: [meta.offset()[0] as u32, meta.offset()[1] as u32],
        strides: [meta.stride()[0] as u32, meta.stride()[1] as u32],
        size: mem.size() as u64,
    };
    s.held.insert(id, Some(sample.clone()));
    let t = Instant::now();
    send_msg(sock, &m, new.then_some(fd))?;
    s.send_ns += t.elapsed().as_nanos() as u64;
    s.sent += 1;
    if new {
        s.fds_sent += 1;
    }
    Ok(())
}

fn send_shm(
    sock: BorrowedFd,
    st: &Mutex<ChildState>,
    ring: &Mutex<Option<Ring>>,
    sample: gst::Sample,
    t_ready: u64,
) -> Result<()> {
    let info = gst_video::VideoInfo::from_caps(sample.caps().context("caps")?)?;
    let buf = sample.buffer().context("buffer")?;
    let mut ring = ring.lock().unwrap();
    if ring.is_none() {
        let slot = info.size();
        let fd = unsafe { libc::memfd_create(c"r17-ring".as_ptr(), libc::MFD_CLOEXEC) };
        anyhow::ensure!(fd >= 0, "memfd_create");
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let total = slot * RING_SLOTS as usize;
        anyhow::ensure!(unsafe { libc::ftruncate(fd.as_raw_fd(), total as i64) } == 0);
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        anyhow::ensure!(base != libc::MAP_FAILED, "mmap");
        let m = Msg {
            kind: K_RING,
            id: RING_SLOTS,
            w: info.width(),
            h: info.height(),
            strides: [info.stride()[0] as u32, 0],
            size: slot as u64,
            ..Default::default()
        };
        send_msg(sock, &m, Some(fd.as_fd()))?;
        *ring = Some(Ring {
            base: base.cast(),
            slot,
            fd,
        });
    }
    let r = ring.as_ref().unwrap();
    let mut s = st.lock().unwrap();
    s.seq += 1;
    let Some(slot) = (0..RING_SLOTS).find(|i| !s.held.contains_key(i)) else {
        s.dropped += 1;
        return Ok(());
    };
    let t = Instant::now();
    let map = buf.map_readable().map_err(|_| anyhow!("map"))?;
    let n = map.len().min(r.slot);
    unsafe {
        std::ptr::copy_nonoverlapping(map.as_ptr(), r.base.add(slot as usize * r.slot), n);
    }
    drop(map);
    s.copy_ns += t.elapsed().as_nanos() as u64;
    let m = Msg {
        kind: K_SHM,
        id: slot,
        seq: s.seq,
        t_ready,
        w: info.width(),
        h: info.height(),
        strides: [info.stride()[0] as u32, 0],
        size: n as u64,
        ..Default::default()
    };
    s.held.insert(slot, None);
    let t = Instant::now();
    send_msg(sock, &m, None)?;
    s.send_ns += t.elapsed().as_nanos() as u64;
    s.sent += 1;
    let _ = r.fd.as_raw_fd();
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Parent: the engine side

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn gpu() -> Result<Gpu> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
        .into_iter()
        .find(|a| a.get_info().name.contains("RADV"))
        .context("no RADV adapter")?;
    let features = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("r17"),
        required_features: features,
        ..Default::default()
    }))?;
    Ok(Gpu { device, queue })
}

/// Imports one plane of a linear DMA-BUF as a sampled texture (and copy source, to verify).
fn import_plane(
    gpu: &Gpu,
    fd: BorrowedFd,
    (w, h): (u32, u32),
    format: wgpu::TextureFormat,
    stride: u64,
    offset: u64,
) -> Result<wgpu::Texture> {
    let owned = fd.try_clone_to_owned()?;
    let size = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUses::RESOURCE | wgpu::TextureUses::COPY_SRC,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
    };
    let hal_tex = unsafe {
        let d = gpu.device.as_hal::<Vulkan>().context("not vulkan")?;
        d.texture_from_dmabuf_fd(owned, &hal_desc, DRM_MOD_LINEAR, stride, offset)
            .map_err(|e| anyhow!("texture_from_dmabuf_fd: {e:?}"))?
    };
    let desc = wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    };
    Ok(unsafe {
        gpu.device.create_texture_from_hal::<Vulkan>(
            hal_tex,
            &desc,
            wgpu::TextureUses::UNINITIALIZED,
        )
    })
}

/// Mean of a 256x4 patch from the top-left of `tex` (first byte of each texel), read back.
fn sample_mean(gpu: &Gpu, tex: &wgpu::Texture) -> Result<f64> {
    let bpp = tex.format().block_copy_size(None).unwrap_or(1);
    let (w, h) = (256u32, 4u32);
    let row = (w * bpp).div_ceil(256) * 256;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    let idx = gpu.queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device.poll(wgpu::PollType::Wait {
        submission_index: Some(idx),
        timeout: Some(Duration::from_secs(2)),
    })?;
    let data = buf.slice(..).get_mapped_range()?;
    let mut sum = 0u64;
    for y in 0..h {
        for x in 0..w {
            sum += data[(y * row + x * bpp) as usize] as u64;
        }
    }
    Ok(sum as f64 / (w * h) as f64)
}

struct Imported {
    _fd: OwnedFd,
    y: wgpu::Texture,
    _uv: wgpu::Texture,
}

struct ShmRing {
    base: *mut u8,
    len: usize,
    slot: usize,
    stride: u32,
    tex: wgpu::Texture,
    _fd: OwnedFd,
}

impl Drop for ShmRing {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

/// One connected child and everything the parent holds for it.
struct Conn {
    child: Child,
    sock: OwnedFd,
    imports: HashMap<u32, Imported>,
    ring: Option<ShmRing>,
    /// The frame "on screen", released when the next one lands.
    current: Option<u32>,
}

fn spawn(kind: &str) -> Result<Conn> {
    let mut sv = [0; 2];
    let r = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    };
    anyhow::ensure!(r == 0, "socketpair");
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
    let theirs_raw = theirs.as_raw_fd();
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["child", kind]);
    unsafe {
        cmd.pre_exec(move || {
            if theirs_raw == CHILD_FD {
                libc::fcntl(CHILD_FD, libc::F_SETFD, 0);
            } else if libc::dup2(theirs_raw, CHILD_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    drop(theirs);
    Ok(Conn {
        child,
        sock: ours,
        imports: HashMap::new(),
        ring: None,
        current: None,
    })
}

#[derive(Default)]
struct Stats {
    frames: u64,
    lat_us: Vec<f64>,
    /// Child ready → parent has the message, before any fence wait.
    recv_us: Vec<f64>,
    worst_gap_ms: f64,
    last: Option<Instant>,
    seq_gaps: u64,
    last_seq: u64,
    upload_us: f64,
}

impl Stats {
    fn frame(&mut self, m: &Msg, t_recv: u64, t_use: u64) {
        self.frames += 1;
        self.recv_us
            .push(t_recv.saturating_sub(m.t_ready) as f64 / 1e3);
        self.lat_us
            .push(t_use.saturating_sub(m.t_ready) as f64 / 1e3);
        let now = Instant::now();
        if let Some(l) = self.last
            && self.frames > 30
        {
            self.worst_gap_ms = self.worst_gap_ms.max((now - l).as_secs_f64() * 1e3);
        }
        self.last = Some(now);
        if self.last_seq != 0 && m.seq > self.last_seq + 1 {
            self.seq_gaps += m.seq - self.last_seq - 1;
        }
        self.last_seq = m.seq;
    }
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p) as usize]
}

/// Handles one message. Returns false when the child has gone.
fn handle(gpu: &Gpu, c: &mut Conn, st: &mut Stats) -> Result<bool> {
    let Some((m, fd)) = recv_msg(c.sock.as_fd())? else {
        return Ok(false);
    };
    let t_recv = now_ns();
    match m.kind {
        K_DMABUF => {
            if let Some(fd) = fd {
                let y = import_plane(
                    gpu,
                    fd.as_fd(),
                    (m.w, m.h),
                    wgpu::TextureFormat::R8Unorm,
                    m.strides[0] as u64,
                    m.offsets[0] as u64,
                )?;
                let uv = import_plane(
                    gpu,
                    fd.as_fd(),
                    (m.w / 2, m.h / 2),
                    wgpu::TextureFormat::Rg8Unorm,
                    m.strides[1] as u64,
                    m.offsets[1] as u64,
                )?;
                c.imports.insert(
                    m.id,
                    Imported {
                        _fd: fd,
                        y,
                        _uv: uv,
                    },
                );
            }
            let imp = c
                .imports
                .get(&m.id)
                .context("frame for an unknown buffer")?;
            wait_written(imp._fd.as_fd());
            st.frame(&m, t_recv, now_ns());
        }
        K_RING => {
            let fd = fd.context("ring without fd")?;
            let len = m.size as usize * m.id as usize;
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            anyhow::ensure!(base != libc::MAP_FAILED, "mmap ring");
            let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: m.w,
                    height: m.h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            c.ring = Some(ShmRing {
                base: base.cast(),
                len,
                slot: m.size as usize,
                stride: m.strides[0],
                tex,
                _fd: fd,
            });
            return Ok(true);
        }
        K_SHM => {
            let r = c.ring.as_ref().context("shm frame before ring")?;
            let t = Instant::now();
            let data = unsafe {
                std::slice::from_raw_parts(r.base.add(m.id as usize * r.slot), m.size as usize)
            };
            gpu.queue.write_texture(
                r.tex.as_image_copy(),
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(r.stride),
                    rows_per_image: Some(m.h),
                },
                r.tex.size(),
            );
            gpu.queue.submit([]);
            st.upload_us += t.elapsed().as_secs_f64() * 1e6;
            st.frame(&m, t_recv, now_ns());
        }
        k => bail!("unexpected message kind {k}"),
    }
    // The compositor latches this frame; the previous one goes back to the child.
    if let Some(prev) = c.current.replace(m.id)
        && prev != m.id
    {
        let rel = Msg {
            kind: K_RELEASE,
            id: prev,
            ..Default::default()
        };
        let _ = send_msg(c.sock.as_fd(), &rel, None);
    }
    let _ = gpu.device.poll(wgpu::PollType::Poll);
    Ok(true)
}

/// Waits for the next message for up to `ms`. Returns true if one is ready.
fn readable(sock: BorrowedFd, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

fn parent(kind: &str, seconds: u64, kill_at: Option<u64>) -> Result<()> {
    let gpu = gpu()?;
    let vram0 = vram_mib();
    let fds0 = fd_count();
    let mut c = spawn(kind)?;
    let mut st = Stats::default();
    let t0 = Instant::now();
    let mut cpu_child_prev = 0.0;
    let mut killed = false;
    let self_pid = std::process::id();
    let mut measure_from: Option<(Instant, f64, u64)> = None;
    let mut child_cpu_total = 0.0;

    while t0.elapsed() < Duration::from_secs(seconds) {
        // Measure from 3 s in, after start-up.
        if measure_from.is_none() && t0.elapsed() > Duration::from_secs(3) {
            measure_from = Some((Instant::now(), cpu_secs(self_pid), st.frames));
            cpu_child_prev = cpu_secs(c.child.id());
            st.lat_us.clear();
            st.recv_us.clear();
            st.worst_gap_ms = 0.0;
            st.upload_us = 0.0;
        }
        if let Some(k) = kill_at
            && !killed
            && t0.elapsed() > Duration::from_secs(k)
        {
            killed = true;
            child_cpu_total += cpu_secs(c.child.id()) - cpu_child_prev;
            let held = c.current;
            let t_kill = Instant::now();
            unsafe { libc::kill(c.child.id() as i32, libc::SIGKILL) };
            // The parent notices when the socket reads EOF.
            loop {
                if readable(c.sock.as_fd(), 50) && !handle(&gpu, &mut c, &mut st)? {
                    break;
                }
                anyhow::ensure!(
                    t_kill.elapsed() < Duration::from_secs(5),
                    "no EOF after kill"
                );
            }
            let detect_ms = t_kill.elapsed().as_secs_f64() * 1e3;
            let _ = c.child.wait();
            // The frame we held is still ours after the child is gone.
            let held_mean = match (&c.ring, held) {
                (Some(r), _) => format!("shm mean {:.1}", sample_mean(&gpu, &r.tex)?),
                (None, Some(id)) => {
                    let imp = c.imports.get(&id).context("held import")?;
                    format!("dmabuf Y mean {:.1}", sample_mean(&gpu, &imp.y)?)
                }
                _ => "nothing held".into(),
            };
            let vram_held = vram_mib();
            drop(c);
            let _ = gpu.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
            std::thread::sleep(Duration::from_millis(300));
            let vram_dropped = vram_mib();
            let t_respawn = Instant::now();
            c = spawn(kind)?;
            cpu_child_prev = 0.0;
            let f0 = st.frames;
            while st.frames == f0 {
                anyhow::ensure!(
                    t_respawn.elapsed() < Duration::from_secs(15),
                    "no frame after respawn"
                );
                if readable(c.sock.as_fd(), 50) && !handle(&gpu, &mut c, &mut st)? {
                    bail!("respawned child exited");
                }
            }
            st.last = None;
            let kill_report = format!(
                "KILL detect_ms={detect_ms:.1} held_frame=[{held_mean}] vram_held={vram_held} vram_after_drop={vram_dropped} vram_base={vram0} first_frame_after_respawn_ms={:.0}",
                t_respawn.elapsed().as_secs_f64() * 1e3
            );
            println!("{kill_report}");
            continue;
        }
        if readable(c.sock.as_fd(), 100) && !handle(&gpu, &mut c, &mut st)? {
            bail!("child exited");
        }
    }
    let (m0, cpu_self_m0, frames_m0) = measure_from.context("run too short")?;
    let secs = m0.elapsed().as_secs_f64();
    child_cpu_total += cpu_secs(c.child.id()) - cpu_child_prev;
    let cpu_self = cpu_secs(self_pid) - cpu_self_m0;
    let frames = st.frames - frames_m0;
    let fds_end = fd_count();
    let vram_end = vram_mib();
    let n = st.lat_us.len().max(1) as f64;
    let mut lat = std::mem::take(&mut st.lat_us);
    let mut recv = std::mem::take(&mut st.recv_us);
    println!(
        "RESULT kind={kind} fps={:.2} recv_us_p50={:.0} recv_us_p99={:.0} lat_us_p50={:.0} lat_us_p99={:.0} lat_us_max={:.0} worst_gap_ms={:.1} seq_gaps={} \
         cpu_parent={:.1}% cpu_child={:.1}% upload_us_avg={:.0} imports={} fds={}->{} vram_delta_mib={}{}",
        frames as f64 / secs,
        pct(&mut recv, 0.5),
        pct(&mut recv, 0.99),
        pct(&mut lat, 0.5),
        pct(&mut lat, 0.99),
        pct(&mut lat, 1.0),
        st.worst_gap_ms,
        st.seq_gaps,
        cpu_self / secs * 100.0,
        child_cpu_total / secs * 100.0,
        st.upload_us / n,
        c.imports.len(),
        fds0,
        fds_end,
        vram_end as i64 - vram0 as i64,
        if killed { " killed=1" } else { "" },
    );
    let _ = std::io::stdout().flush();
    // Closing the socket tells the child to print its stats and exit.
    let mut child = c.child;
    drop(c.sock);
    let _ = child.wait();
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("child") => child(args.get(1).context("child kind")?),
        Some(kind) => {
            let mut seconds = 30;
            let mut kill_at = None;
            let mut it = args.iter().skip(1);
            while let Some(k) = it.next() {
                let v = it.next().context("value")?;
                match k.as_str() {
                    "--seconds" => seconds = v.parse()?,
                    "--kill-at" => kill_at = Some(v.parse()?),
                    x => bail!("unknown option {x}"),
                }
            }
            parent(kind, seconds, kill_at)
        }
        None => bail!(
            "usage: r17-frame-transport <mevo|pixy|cpu1080|cpu720> [--seconds N] [--kill-at S]"
        ),
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! VA-allocated output frames for the wgpu compositor (Phase 2 §2.7).
//!
//! The compositor renders the program into linear NV12 frames that VA itself allocated, on the
//! VA display every pipeline shares, and hands the same memory to `vah264enc`/`vah265enc`.
//! GStreamer 1.28's VA encoders leak frames from any other allocator (R16: Vulkan-allocated
//! frames ran the encoder's reconstruct pool dry after four frames), so VA must allocate them.
//!
//! The allocator API isn't in gstreamer-rs, and linking `libgstva-1.0` would make it a build
//! dependency everywhere, so it's loaded at run time; without it, the compositor reads frames
//! back instead.
#![allow(unsafe_code)] // FFI into libgstva

use std::ffi::c_char;
use std::sync::OnceLock;

use gstreamer as gst;
use gstreamer::glib::translate::{FromGlibPtrFull, ToGlibPtr};
use gstreamer_video as gst_video;

use crate::frames;

const VA_DISPLAY: &str = "gst.va.display.handle";
const RENDER_NODE: &std::ffi::CStr = c"/dev/dri/renderD128";
const USAGE_HINT_ENCODER: u32 = 0x2;
const MOD_LINEAR: u64 = 0;

type DisplayNew = unsafe extern "C" fn(*const c_char) -> *mut gst::ffi::GstObject;
type AllocatorNew = unsafe extern "C" fn(*mut gst::ffi::GstObject) -> *mut gst::ffi::GstAllocator;
type SetFormat = unsafe extern "C" fn(
    *mut gst::ffi::GstAllocator,
    *mut gst_video::ffi::GstVideoInfoDmaDrm,
    u32,
) -> gst::glib::ffi::gboolean;
type SetupBuffer = unsafe extern "C" fn(
    *mut gst::ffi::GstAllocator,
    *mut gst::ffi::GstBuffer,
) -> gst::glib::ffi::gboolean;
type ContextSetDisplay = unsafe extern "C" fn(*mut gst::ffi::GstContext, *mut gst::ffi::GstObject);

struct Lib {
    _lib: libloading::Library,
    display_new: DisplayNew,
    allocator_new: AllocatorNew,
    set_format: SetFormat,
    setup_buffer: SetupBuffer,
    context_set_display: ContextSetDisplay,
}

fn lib() -> Result<&'static Lib, String> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: loading GStreamer's own VA library; its initialisers only register types.
        let lib = unsafe { libloading::Library::new("libgstva-1.0.so.0") }
            .map_err(|e| format!("libgstva-1.0: {e}"))?;
        // SAFETY: each symbol is looked up with the signature its header declares.
        unsafe {
            let display_new = *lib
                .get::<DisplayNew>(b"gst_va_display_drm_new_from_path\0")
                .map_err(|e| e.to_string())?;
            let allocator_new = *lib
                .get::<AllocatorNew>(b"gst_va_dmabuf_allocator_new\0")
                .map_err(|e| e.to_string())?;
            let set_format = *lib
                .get::<SetFormat>(b"gst_va_dmabuf_allocator_set_format\0")
                .map_err(|e| e.to_string())?;
            let setup_buffer = *lib
                .get::<SetupBuffer>(b"gst_va_dmabuf_allocator_setup_buffer\0")
                .map_err(|e| e.to_string())?;
            let context_set_display = *lib
                .get::<ContextSetDisplay>(b"gst_context_set_va_display\0")
                .map_err(|e| e.to_string())?;
            Ok(Lib {
                _lib: lib,
                display_new,
                allocator_new,
                set_format,
                setup_buffer,
                context_set_display,
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// The VA display every pipeline shares: the one already published, or a new one on the
/// render node, published now so pipelines started later use it too.
pub fn shared_display() -> Result<gst::Object, String> {
    let _ = gst::init();
    let from = |ctx: &gst::Context| {
        ctx.structure()
            .get::<gst::Object>("gst-display")
            .map_err(|e| format!("VA display context: {e}"))
    };
    if let Some(ctx) = frames::shared_va_context() {
        return from(&ctx);
    }
    let lib = lib()?;
    // SAFETY: a NUL-terminated path; returns a new reference or NULL.
    let raw = unsafe { (lib.display_new)(RENDER_NODE.as_ptr()) };
    if raw.is_null() {
        return Err(format!(
            "no VA display on {}",
            RENDER_NODE.to_string_lossy()
        ));
    }
    // SAFETY: a full reference to a GstObject we now own.
    let display: gst::Object = unsafe { gst::Object::from_glib_full(raw) };
    let mut ctx = gst::Context::new(VA_DISPLAY, true);
    // SAFETY: a fresh, writable context and a valid display; the context takes its own ref.
    unsafe {
        (lib.context_set_display)(
            ctx.get_mut().expect("fresh context").as_mut_ptr(),
            display.to_glib_none().0,
        )
    };
    from(&frames::share_va_context(ctx))
}

/// A VA-allocated linear NV12 frame: its memory and layout.
pub struct VaFrame {
    pub memory: gst::Memory,
    pub offsets: [usize; 2],
    pub strides: [i32; 2],
}

/// `count` linear NV12 frames of `width`×`height` on `display`, allocated for encoding.
pub fn frames(
    display: &gst::Object,
    width: u32,
    height: u32,
    count: usize,
) -> Result<Vec<VaFrame>, String> {
    let lib = lib()?;
    // SAFETY: a valid display; returns a full reference or NULL.
    let raw = unsafe { (lib.allocator_new)(display.to_glib_none().0) };
    if raw.is_null() {
        return Err("no VA DMA-BUF allocator".into());
    }
    // SAFETY: a full reference to a GstAllocator we now own.
    let alloc: gst::Allocator = unsafe { gst::Allocator::from_glib_full(raw) };
    let vinfo = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, width, height)
        .build()
        .map_err(|e| e.to_string())?;
    // SAFETY: zeroed then initialised by GStreamer before use.
    let mut info: gst_video::ffi::GstVideoInfoDmaDrm = unsafe { std::mem::zeroed() };
    unsafe {
        gst_video::ffi::gst_video_info_dma_drm_init(&mut info);
        info.vinfo = *vinfo.to_glib_none().0;
    }
    info.drm_fourcc = u32::from_le_bytes(*b"NV12");
    info.drm_modifier = MOD_LINEAR;
    // SAFETY: valid allocator and info; VA fills in the layout it will allocate.
    let ok = unsafe { (lib.set_format)(alloc.to_glib_none().0, &mut info, USAGE_HINT_ENCODER) };
    if ok == 0 {
        return Err(format!("VA won't allocate linear NV12 at {width}×{height}"));
    }
    if info.drm_modifier != MOD_LINEAR {
        return Err(format!(
            "VA gave modifier {:#x}, not linear",
            info.drm_modifier
        ));
    }
    let offsets = [info.vinfo.offset[0], info.vinfo.offset[1]];
    let strides = [info.vinfo.stride[0], info.vinfo.stride[1]];
    (0..count)
        .map(|_| {
            let mut buf = gst::Buffer::new();
            // SAFETY: a fresh, writable buffer and the allocator its format was set on.
            let ok = unsafe {
                (lib.setup_buffer)(
                    alloc.to_glib_none().0,
                    buf.get_mut().expect("fresh buffer").as_mut_ptr(),
                )
            };
            if ok == 0 || buf.n_memory() != 1 {
                return Err("VA couldn't set up an output frame".to_string());
            }
            Ok(VaFrame {
                memory: buf.peek_memory(0).to_owned(),
                offsets,
                strides,
            })
        })
        .collect()
}

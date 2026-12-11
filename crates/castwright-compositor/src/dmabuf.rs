// SPDX-License-Identifier: AGPL-3.0-or-later
//! Importing decoded frames as DMA-BUFs (Linux, Vulkan): the GPU samples the decoder's own
//! buffer, with no download and no upload [R16: uploading capped the canvas at about 19 fps].
//!
//! Only linear NV12 is taken: Y as an R8 texture and UV as an RG8 texture over the same fd, at
//! the plane offsets and strides the decoder reports. Decoders recycle a small pool of
//! buffers, so callers import each buffer once and key it by [`inode`].
//!
//! Browser views painted on the GPU arrive as single-plane BGRA
//! ([`FrameCopier::import_bgra_dmabuf`], castwright/castwright#431). Those are copied, not
//! drawn in place: CEF reuses its buffer as soon as the copy is done. CEF's buffers come with
//! an *implicit* modifier, and on radeonsi that means tiled, not linear: they're imported the
//! way radv reads a radeonsi buffer's own layout ([`BgraLayout::Implicit`]).
#![allow(unsafe_code)] // Vulkan external-memory import and poll(2) on the fd

use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use crate::{Compositor, CopySource, Error, FrameCopier, Kind, SourceTexture, YuvMatrix};

/// `DRM_FORMAT_MOD_LINEAR`.
pub const MOD_LINEAR: u64 = 0;

/// A DMA-BUF's identity: the same buffer has the same inode whichever fd it arrives on.
pub fn inode(fd: BorrowedFd<'_>) -> std::io::Result<u64> {
    Ok(identity(fd)?.1)
}

/// A DMA-BUF's identity as (`st_dev`, `st_ino`): the same buffer gives the same pair on
/// every fd it arrives on, and a live buffer's pair is never another's.
pub fn identity(fd: BorrowedFd<'_>) -> std::io::Result<(u64, u64)> {
    let f = std::fs::File::from(fd.try_clone_to_owned()?);
    let m = f.metadata()?;
    Ok((m.dev(), m.ino()))
}

/// A DMA-BUF's size in bytes (a DMA-BUF seeks to its end to say), if it says.
pub fn size(fd: BorrowedFd<'_>) -> Option<u64> {
    // SAFETY: lseek on a borrowed, open fd. A DMA-BUF's file offset means nothing to anyone,
    // so moving it (it's shared with every dup) is harmless.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    (end > 0).then_some(end as u64)
}

/// Wait (up to `timeout`) for the producer's pending writes to `fd` to land: a DMA-BUF polls
/// readable once its write fence has signalled. Returns whether it did in time.
pub fn wait_written(fd: BorrowedFd<'_>, timeout: Duration) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd for the duration of the call; the fd is borrowed, so open.
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

/// How a BGRA buffer's pixels are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgraLayout {
    /// `DRM_FORMAT_MOD_LINEAR`: rows at the plane's stride and offset.
    Linear,
    /// `DRM_FORMAT_MOD_INVALID`: the layout the driver that made the buffer recorded with it.
    ///
    /// Imported the way radv takes a buffer from radeonsi that has no modifier: an image with
    /// optimal tiling and *no* modifier info, then the fd as that image's dedicated memory.
    /// radv then reads the buffer's tiling from the metadata radeonsi attached to it in the
    /// kernel, and lays the image out to match (radv_alloc_memory: "a basic ability to import
    /// radeonsi images that don't have DCC", in Mesa from at least 22.3 through 26.0). The
    /// image must be the size the buffer was allocated at, so its pitch comes out the same.
    /// Not guaranteed by any spec, and gone from Mesa's main branch: whoever imports this way
    /// checks the pixels.
    Implicit,
}

/// One plane of an NV12 frame in a DMA-BUF.
#[derive(Debug, Clone, Copy)]
pub struct Plane {
    pub offset: u64,
    pub stride: u64,
}

impl Compositor {
    /// Import a linear NV12 frame from `fd` as a source texture, with no copy. The texture
    /// samples the buffer itself: keep the buffer (and don't let its producer write to it
    /// again) until frames drawn from it have rendered.
    pub fn import_nv12_dmabuf(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        planes: [Plane; 2],
        matrix: YuvMatrix,
    ) -> Result<SourceTexture, Error> {
        if !self.can_import {
            return Err(Error::Invalid("this GPU can't import DMA-BUFs".into()));
        }
        if width == 0 || height == 0 {
            return Err(Error::Invalid(format!("frame {width}×{height}")));
        }
        let y = self.import_plane(fd, width, height, wgpu::TextureFormat::R8Unorm, planes[0])?;
        let uv = self.import_plane(
            fd,
            width.div_ceil(2),
            height.div_ceil(2),
            wgpu::TextureFormat::Rg8Unorm,
            planes[1],
        )?;
        Ok(SourceTexture {
            kind: Kind::Nv12(matrix),
            width,
            height,
            a_view: y.create_view(&Default::default()),
            b_view: Some(uv.create_view(&Default::default())),
            a: y,
            b: Some(uv),
        })
    }

    /// Import a linear NV12 DMA-BUF as an output target: [`Compositor::convert`] then
    /// writes the frame straight into the buffer, for an encoder to read with no copy.
    pub fn import_nv12_target_dmabuf(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        planes: [Plane; 2],
    ) -> Result<crate::Nv12Target, Error> {
        if !self.can_import {
            return Err(Error::Invalid("this GPU can't import DMA-BUFs".into()));
        }
        if width == 0 || height == 0 || width % 2 == 1 || height % 2 == 1 {
            return Err(Error::Invalid(format!("NV12 output {width}×{height}")));
        }
        let y = self.import(
            fd,
            width,
            height,
            wgpu::TextureFormat::R8Unorm,
            planes[0],
            true,
        )?;
        let uv = self.import(
            fd,
            width / 2,
            height / 2,
            wgpu::TextureFormat::Rg8Unorm,
            planes[1],
            true,
        )?;
        Ok(crate::Nv12Target {
            width,
            height,
            y_view: y.create_view(&Default::default()),
            uv_view: uv.create_view(&Default::default()),
            y,
            uv,
        })
    }

    fn import_plane(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        plane: Plane,
    ) -> Result<wgpu::Texture, Error> {
        self.import(fd, width, height, format, plane, false)
    }

    fn import(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        plane: Plane,
        target: bool,
    ) -> Result<wgpu::Texture, Error> {
        let usage = if target { Usage::Target } else { Usage::Source };
        import(&self.device, fd, width, height, format, plane, usage)
    }
}

impl FrameCopier {
    /// Import a single-plane BGRA DMA-BUF (`DRM_FORMAT_ARGB8888`) holding a `width`×`height`
    /// frame, to copy from with [`FrameCopier::copy_bgra`]. `allocated` is the size the buffer
    /// was made at, if bigger than the frame (CEF rounds small views up). The copy source reads
    /// the buffer itself: drop it, or at least stop copying from it, before the producer writes
    /// the buffer again. A buffer that comes round again can be imported once and kept (key it
    /// by [`identity`]).
    pub fn import_bgra_dmabuf(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        allocated: (u32, u32),
        plane: Plane,
        layout: BgraLayout,
    ) -> Result<CopySource, Error> {
        if !self.can_import {
            return Err(Error::Invalid("this GPU can't import DMA-BUFs".into()));
        }
        if layout == BgraLayout::Implicit {
            if width == 0 || height == 0 {
                return Err(Error::Invalid(format!("BGRA frame {width}×{height}")));
            }
            if plane.offset != 0 {
                // The driver's layout starts at the start of the buffer.
                return Err(Error::Invalid(format!(
                    "an implicit-layout buffer at offset {}",
                    plane.offset
                )));
            }
            let (aw, ah) = (allocated.0.max(width), allocated.1.max(height));
            let tex = self.import_implicit_bgra(fd, aw, ah)?;
            return Ok(CopySource { tex, width, height });
        }
        if width == 0 || height == 0 || plane.stride < u64::from(width) * 4 {
            return Err(Error::Invalid(format!(
                "BGRA frame {width}×{height} at stride {}",
                plane.stride
            )));
        }
        // The plane must fit in the buffer, at the producer's own stride (CEF pads small
        // views' rows: 3584 bytes for 800 px, 2048 for 400 px).
        let need = plane.offset + plane.stride * u64::from(height);
        if let Some(have) = size(fd)
            && have < need
        {
            return Err(Error::Invalid(format!(
                "a {width}×{height} plane at offset {} stride {} needs {need} bytes; the buffer has {have}",
                plane.offset, plane.stride
            )));
        }
        import(
            &self.device,
            fd,
            width,
            height,
            wgpu::TextureFormat::Bgra8Unorm,
            plane,
            Usage::CopySource,
        )
        .map(|tex| CopySource { tex, width, height })
        .map_err(|e| match e {
            // wgpu-hal says only "Unexpected": find out which step Vulkan balks at.
            Error::Device(msg) => Error::Device(format!(
                "{msg} ({})",
                self.diagnose_bgra_import(fd, width, height, plane)
            )),
            e => e,
        })
    }

    /// The [`BgraLayout::Implicit`] import: done here with ash, since wgpu-hal's DMA-BUF import
    /// always states a modifier. The image and its memory go to wgpu, which frees them when
    /// the texture is dropped.
    fn import_implicit_bgra(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
    ) -> Result<wgpu::Texture, Error> {
        use ash::vk;
        use std::os::fd::IntoRawFd;
        use wgpu::hal::api::Vulkan;
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let vk_err =
            |what: &str, r: vk::Result| Error::Device(format!("DMA-BUF import: {what}: {r:?}"));
        // SAFETY: the device is Vulkan with VULKAN_EXTERNAL_MEMORY_DMA_BUF (`can_import`, so
        // VK_KHR_external_memory_fd and VK_EXT_external_memory_dma_buf are enabled). Every
        // object made here is destroyed on the way out of a failure, and on success handed to
        // wgpu-hal with the memory as the texture's own (it frees both). The fd is duplicated:
        // Vulkan takes the duplicate on a successful import; on a failed one we close it.
        let hal_tex = unsafe {
            let d = self
                .device
                .as_hal::<Vulkan>()
                .ok_or_else(|| Error::Invalid("not a Vulkan device".into()))?;
            let raw = d.raw_device();
            let ext =
                ash::khr::external_memory_fd::Device::new(d.shared_instance().raw_instance(), raw);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                // Optimal, with no modifier info: what lets radv take the buffer's own layout.
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut external);
            let image = raw
                .create_image(&info, None)
                .map_err(|r| vk_err("vkCreateImage", r))?;
            let req = raw.get_image_memory_requirements(image);
            let mut props = vk::MemoryFdPropertiesKHR::default();
            if let Err(r) = ext.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut props,
            ) {
                raw.destroy_image(image, None);
                return Err(vk_err("vkGetMemoryFdPropertiesKHR", r));
            }
            let types = req.memory_type_bits & props.memory_type_bits;
            if types == 0 {
                raw.destroy_image(image, None);
                return Err(Error::Device(format!(
                    "DMA-BUF import: no memory type fits both the image ({:#x}) and the buffer ({:#x})",
                    req.memory_type_bits, props.memory_type_bits
                )));
            }
            let dup = match fd.try_clone_to_owned() {
                Ok(f) => f.into_raw_fd(),
                Err(e) => {
                    raw.destroy_image(image, None);
                    return Err(Error::Invalid(format!("dup DMA-BUF fd: {e}")));
                }
            };
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(dup);
            // Dedicated to the image: radv lays out a dedicated import's image from the
            // buffer's metadata.
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(types.trailing_zeros())
                .push_next(&mut import)
                .push_next(&mut dedicated);
            let memory = match raw.allocate_memory(&alloc, None) {
                Ok(m) => m,
                Err(r) => {
                    libc::close(dup);
                    raw.destroy_image(image, None);
                    return Err(vk_err("vkAllocateMemory", r));
                }
            };
            if let Err(r) = raw.bind_image_memory(image, memory, 0) {
                raw.free_memory(memory, None);
                raw.destroy_image(image, None);
                return Err(vk_err("vkBindImageMemory", r));
            }
            let hal_desc = wgpu::hal::TextureDescriptor {
                label: Some("cw-dmabuf-implicit"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUses::COPY_SRC,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: vec![],
            };
            d.texture_from_raw(
                image,
                &hal_desc,
                None,
                wgpu::hal::vulkan::TextureMemory::Dedicated(memory),
            )
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("cw-dmabuf-implicit"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        // SAFETY: `hal_tex` was made on this device with a matching descriptor.
        Ok(unsafe {
            self.device.create_texture_from_hal::<Vulkan>(
                hal_tex,
                &desc,
                wgpu::TextureUses::UNINITIALIZED,
            )
        })
    }

    /// Redo the checks a BGRA DMA-BUF import makes, step by step, to say which one fails and
    /// with what Vulkan result: the fd's memory types, the image the layout makes, the memory
    /// that image needs, and the buffer's size.
    fn diagnose_bgra_import(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        plane: Plane,
    ) -> String {
        use ash::vk;
        use wgpu::hal::api::Vulkan;
        // SAFETY: only queries, and an image created and destroyed here; the fd is borrowed
        // and never handed to Vulkan to own.
        unsafe {
            let Some(d) = self.device.as_hal::<Vulkan>() else {
                return "not a Vulkan device".into();
            };
            let raw = d.raw_device();
            let instance = d.shared_instance().raw_instance();
            let ext = ash::khr::external_memory_fd::Device::new(instance, raw);
            let mut props = vk::MemoryFdPropertiesKHR::default();
            let fd_types = match ext.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut props,
            ) {
                Ok(()) => format!("fd memory types {:#x}", props.memory_type_bits),
                Err(r) => format!("vkGetMemoryFdPropertiesKHR: {r:?}"),
            };
            let layout = vk::SubresourceLayout {
                offset: plane.offset,
                row_pitch: plane.stride,
                size: 0,
                array_pitch: 0,
                depth_pitch: 0,
            };
            let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(MOD_LINEAR)
                .plane_layouts(std::slice::from_ref(&layout));
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut external)
                .push_next(&mut modifier);
            let image = match raw.create_image(&info, None) {
                Ok(image) => {
                    let req = raw.get_image_memory_requirements(image);
                    raw.destroy_image(image, None);
                    format!(
                        "image needs {} bytes in memory types {:#x}",
                        req.size, req.memory_type_bits
                    )
                }
                Err(r) => format!("vkCreateImage: {r:?}"),
            };
            let buffer = size(fd).map_or("buffer size unknown".into(), |n| {
                format!("buffer has {n} bytes")
            });
            format!(
                "{fd_types}; {image}; {buffer}; offset {} stride {}",
                plane.offset, plane.stride
            )
        }
    }
}

/// What an imported texture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    /// Sampled by the compositor.
    Source,
    /// Rendered into.
    Target,
    /// Copied from.
    CopySource,
}

fn import(
    device: &wgpu::Device,
    fd: BorrowedFd<'_>,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    plane: Plane,
    usage: Usage,
) -> Result<wgpu::Texture, Error> {
    use wgpu::hal::api::Vulkan;
    let owned = fd
        .try_clone_to_owned()
        .map_err(|e| Error::Invalid(format!("dup DMA-BUF fd: {e}")))?;
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let (hal_usage, wgpu_usage) = match usage {
        Usage::Source => (
            wgpu::TextureUses::RESOURCE,
            wgpu::TextureUsages::TEXTURE_BINDING,
        ),
        Usage::Target => (
            wgpu::TextureUses::COLOR_TARGET,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        ),
        Usage::CopySource => (wgpu::TextureUses::COPY_SRC, wgpu::TextureUsages::COPY_SRC),
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("cw-dmabuf"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: hal_usage,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
    };
    // SAFETY: callers check the device is Vulkan with VULKAN_EXTERNAL_MEMORY_DMA_BUF
    // (`can_import`); Vulkan takes ownership of the duplicated fd. The plane's offset and
    // stride come from the producer's own layout of this linear buffer.
    let hal_tex = unsafe {
        let d = device
            .as_hal::<Vulkan>()
            .ok_or_else(|| Error::Invalid("not a Vulkan device".into()))?;
        d.texture_from_dmabuf_fd(owned, &hal_desc, MOD_LINEAR, plane.stride, plane.offset)
            .map_err(|e| Error::Device(format!("DMA-BUF import: {e:?}")))?
    };
    let desc = wgpu::TextureDescriptor {
        label: Some("cw-dmabuf"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu_usage,
        view_formats: &[],
    };
    // SAFETY: `hal_tex` was made on this device with a matching descriptor.
    Ok(unsafe {
        device.create_texture_from_hal::<Vulkan>(hal_tex, &desc, wgpu::TextureUses::UNINITIALIZED)
    })
}

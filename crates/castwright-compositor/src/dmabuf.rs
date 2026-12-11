// SPDX-License-Identifier: AGPL-3.0-or-later
//! Importing decoded frames as DMA-BUFs (Linux, Vulkan): the GPU samples the decoder's own
//! buffer, with no download and no upload [R16: uploading capped the canvas at about 19 fps].
//!
//! Only linear NV12 is taken: Y as an R8 texture and UV as an RG8 texture over the same fd, at
//! the plane offsets and strides the decoder reports. Decoders recycle a small pool of
//! buffers, so callers import each buffer once and key it by [`inode`].
//!
//! Browser views painted on the GPU arrive as single-plane linear BGRA
//! ([`FrameCopier::import_bgra_dmabuf`], castwright/castwright#431). Those are copied, not
//! drawn in place: CEF reuses its buffer as soon as the copy is done.
#![allow(unsafe_code)] // Vulkan external-memory import and poll(2) on the fd

use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use crate::{Compositor, CopySource, Error, FrameCopier, Kind, SourceTexture, YuvMatrix};

/// `DRM_FORMAT_MOD_LINEAR`.
pub const MOD_LINEAR: u64 = 0;

/// A DMA-BUF's identity: the same buffer has the same inode whichever fd it arrives on.
pub fn inode(fd: BorrowedFd<'_>) -> std::io::Result<u64> {
    let f = std::fs::File::from(fd.try_clone_to_owned()?);
    Ok(f.metadata()?.ino())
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
    /// Import a single-plane linear BGRA DMA-BUF (`DRM_FORMAT_ARGB8888`) to copy from with
    /// [`FrameCopier::copy_bgra`]. The copy source reads the buffer itself: drop it, or at
    /// least stop copying from it, before the producer writes the buffer again. A buffer
    /// that comes round again can be imported once and kept (key it by [`inode`]).
    pub fn import_bgra_dmabuf(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        plane: Plane,
    ) -> Result<CopySource, Error> {
        if !self.can_import {
            return Err(Error::Invalid("this GPU can't import DMA-BUFs".into()));
        }
        if width == 0 || height == 0 || plane.stride < u64::from(width) * 4 {
            return Err(Error::Invalid(format!(
                "BGRA frame {width}×{height} at stride {}",
                plane.stride
            )));
        }
        let tex = import(
            &self.device,
            fd,
            width,
            height,
            wgpu::TextureFormat::Bgra8Unorm,
            plane,
            Usage::CopySource,
        )?;
        Ok(CopySource { tex })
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

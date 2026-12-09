// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bringing frames that already live in GPU-shareable memory into the compositor without a
//! copy (#354). One trait, [`GpuImport`], with one kind of shared frame per OS:
//!
//! | OS | [`SharedFrame`] | status |
//! |---|---|---|
//! | Linux | `DmaBuf`: a linear NV12 DMA-BUF fd and its plane layout ([`crate::dmabuf`]) | done (R16) |
//! | macOS | an `IOSurface` from VideoToolbox / AVFoundation | Phase 3 (#360) |
//! | Windows | a D3D12 shared NT handle | Phase 4 (#206) |
//!
//! Frames in system memory don't come through here: [`Compositor::upload`] copies them, and is
//! the fallback whenever [`GpuImport::can_import`] says no.

use std::marker::PhantomData;

use crate::{Compositor, Error, Gpu, Nv12Target, SourceTexture, YuvMatrix};

/// A kind of shared GPU memory a frame can arrive in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// Linux DMA-BUFs (Vulkan external memory).
    DmaBuf,
    /// macOS IOSurfaces (Metal).
    IoSurface,
    /// Windows D3D12 shared handles.
    D3d12Shared,
}

/// One NV12 frame in shared GPU memory, borrowed for the import.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum SharedFrame<'a> {
    /// A linear NV12 DMA-BUF: Y then UV planes in one buffer.
    #[cfg(target_os = "linux")]
    DmaBuf {
        fd: std::os::fd::BorrowedFd<'a>,
        planes: [crate::dmabuf::Plane; 2],
    },
    #[doc(hidden)]
    _Unused(PhantomData<&'a ()>, std::convert::Infallible),
}

impl SharedFrame<'_> {
    pub fn kind(&self) -> ImportKind {
        match self {
            #[cfg(target_os = "linux")]
            SharedFrame::DmaBuf { .. } => ImportKind::DmaBuf,
            SharedFrame::_Unused(_, never) => match *never {},
        }
    }
}

/// Zero-copy import of frames in shared GPU memory.
pub trait GpuImport {
    /// Whether frames of `kind` can be imported on this GPU. When not, the caller downloads
    /// the frame and uploads it.
    fn can_import(&self, kind: ImportKind) -> bool;

    /// A source texture that samples `frame` itself. Keep the frame's memory (and its producer
    /// off it) until frames drawn from it have rendered.
    fn import_nv12(
        &self,
        frame: SharedFrame<'_>,
        width: u32,
        height: u32,
        matrix: YuvMatrix,
    ) -> Result<SourceTexture, Error>;

    /// An output target over `frame`: [`Compositor::convert`] writes the program straight
    /// into it, for an encoder to read with no copy.
    fn import_nv12_target(
        &self,
        frame: SharedFrame<'_>,
        width: u32,
        height: u32,
    ) -> Result<Nv12Target, Error>;
}

/// The kinds a GPU can import, from what it was opened with.
fn gpu_can_import(dmabuf: bool, kind: ImportKind) -> bool {
    match kind {
        ImportKind::DmaBuf => dmabuf,
        ImportKind::IoSurface | ImportKind::D3d12Shared => false,
    }
}

impl Gpu {
    /// Whether this GPU can import frames of `kind` (see [`GpuImport`]).
    pub fn can_import(&self, kind: ImportKind) -> bool {
        gpu_can_import(self.dmabuf, kind)
    }
}

fn unsupported(kind: ImportKind) -> Error {
    Error::Invalid(format!("this GPU can't import {kind:?} frames"))
}

impl GpuImport for Compositor {
    fn can_import(&self, kind: ImportKind) -> bool {
        gpu_can_import(self.can_import, kind)
    }

    fn import_nv12(
        &self,
        frame: SharedFrame<'_>,
        width: u32,
        height: u32,
        matrix: YuvMatrix,
    ) -> Result<SourceTexture, Error> {
        if !GpuImport::can_import(self, frame.kind()) {
            return Err(unsupported(frame.kind()));
        }
        match frame {
            #[cfg(target_os = "linux")]
            SharedFrame::DmaBuf { fd, planes } => {
                self.import_nv12_dmabuf(fd, width, height, planes, matrix)
            }
            SharedFrame::_Unused(_, never) => {
                let _ = (width, height, matrix);
                match never {}
            }
        }
    }

    fn import_nv12_target(
        &self,
        frame: SharedFrame<'_>,
        width: u32,
        height: u32,
    ) -> Result<Nv12Target, Error> {
        if !GpuImport::can_import(self, frame.kind()) {
            return Err(unsupported(frame.kind()));
        }
        match frame {
            #[cfg(target_os = "linux")]
            SharedFrame::DmaBuf { fd, planes } => {
                self.import_nv12_target_dmabuf(fd, width, height, planes)
            }
            SharedFrame::_Unused(_, never) => {
                let _ = (width, height);
                match never {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dmabufs_import_until_iosurface_and_d3d12_land() {
        assert!(gpu_can_import(true, ImportKind::DmaBuf));
        assert!(!gpu_can_import(false, ImportKind::DmaBuf));
        for k in [ImportKind::IoSurface, ImportKind::D3d12Shared] {
            assert!(!gpu_can_import(true, k), "{k:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dmabuf_frame_is_a_dmabuf() {
        use std::os::fd::AsFd;
        let f = std::fs::File::open("/dev/null").unwrap();
        let p = crate::dmabuf::Plane {
            offset: 0,
            stride: 0,
        };
        let frame = SharedFrame::DmaBuf {
            fd: f.as_fd(),
            planes: [p, p],
        };
        assert_eq!(frame.kind(), ImportKind::DmaBuf);
    }
}

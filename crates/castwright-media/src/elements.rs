// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which GStreamer elements each OS uses (#352): cameras, screens, audio in, and the H.264 /
//! HEVC / AAC encoders. Pipelines name elements through these tables, so macOS (Phase 3) and
//! Windows (Phase 4) fill in their own rows without touching how pipelines are put together.
//!
//! Hardware encoders are picked by what [`crate::MediaCaps`] found, not by the OS the engine
//! was built for: [`MediaCaps::detect`](crate::MediaCaps) probes only this OS's
//! [`Table::accel_probe`] elements, so on Linux it's VA or software exactly as before.

use castwright_core::model::Codec;

/// The OS a table is for. Every Unix that isn't macOS uses Linux's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    MacOs,
    Windows,
}

impl Os {
    pub const CURRENT: Os = if cfg!(target_os = "macos") {
        Os::MacOs
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    };
}

/// A GPU encode block an encoder runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accel {
    /// VA-API (`va` plugin): AMD and Intel on Linux.
    Va,
    /// Apple's VideoToolbox (`applemedia` plugin).
    VideoToolbox,
}

/// One codec's encoders on one OS: a hardware one when the GPU has it, and the software
/// fallback that always works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoders {
    pub hardware: Option<(Accel, &'static str)>,
    pub software: &'static str,
}

/// One OS's elements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
    pub os: Os,
    /// Cameras and capture cards.
    pub camera: &'static str,
    /// Whole screens and windows.
    pub screen: &'static str,
    /// Mics, interfaces, and what the system plays where the OS allows it.
    pub audio_in: &'static str,
    pub h264: Encoders,
    pub hevc: Encoders,
    /// The AAC encoder every stream and recording uses.
    pub aac: &'static str,
    /// The elements that must all exist for [`Self::accel`] to be on.
    pub accel_probe: &'static [&'static str],
    /// The encode block this OS's hardware encoders use.
    pub accel: Option<Accel>,
}

/// BENCH's: V4L2 cameras, PipeWire screens and audio, VA encode on the G11.
pub const LINUX: Table = Table {
    os: Os::Linux,
    camera: "v4l2src",
    screen: "pipewiresrc",
    audio_in: "pipewiresrc",
    h264: Encoders {
        hardware: Some((Accel::Va, "vah264enc")),
        software: "x264enc",
    },
    hevc: Encoders {
        hardware: Some((Accel::Va, "vah265enc")),
        software: "x265enc",
    },
    aac: "avenc_aac",
    accel_probe: &["vapostproc", "vajpegdec"],
    accel: Some(Accel::Va),
};

/// The DJ and Venue rigs': AVFoundation cameras and screens, CoreAudio, VideoToolbox encode
/// (the `_hw` variants refuse to fall back to Apple's software encoder).
pub const MACOS: Table = Table {
    os: Os::MacOs,
    camera: "avfvideosrc",
    screen: "avfvideosrc",
    audio_in: "osxaudiosrc",
    h264: Encoders {
        hardware: Some((Accel::VideoToolbox, "vtenc_h264_hw")),
        software: "x264enc",
    },
    hevc: Encoders {
        hardware: Some((Accel::VideoToolbox, "vtenc_h265_hw")),
        software: "x265enc",
    },
    aac: "avenc_aac",
    accel_probe: &["vtenc_h264_hw"],
    accel: Some(Accel::VideoToolbox),
};

/// Phase 4's (#206): Media Foundation cameras, WGC screens through d3d12, WASAPI. The d3d12
/// encoders (NVENC, QSV, AMF) come with Phase 4; until then it's software.
pub const WINDOWS: Table = Table {
    os: Os::Windows,
    camera: "mfvideosrc",
    screen: "d3d12screencapturesrc",
    audio_in: "wasapi2src",
    h264: Encoders {
        hardware: None,
        software: "x264enc",
    },
    hevc: Encoders {
        hardware: None,
        software: "x265enc",
    },
    aac: "avenc_aac",
    accel_probe: &[],
    accel: None,
};

pub fn table(os: Os) -> &'static Table {
    match os {
        Os::Linux => &LINUX,
        Os::MacOs => &MACOS,
        Os::Windows => &WINDOWS,
    }
}

/// This OS's table.
pub fn current() -> &'static Table {
    table(Os::CURRENT)
}

/// Every table, for looking an element up whatever OS it's from.
pub const ALL: [&Table; 3] = [&LINUX, &MACOS, &WINDOWS];

/// The encode block `caps` says is usable, if any.
pub fn accel(caps: crate::MediaCaps) -> Option<Accel> {
    if caps.va {
        Some(Accel::Va)
    } else if caps.videotoolbox {
        Some(Accel::VideoToolbox)
    } else {
        None
    }
}

/// The encoder for `codec` given what `caps` found: the hardware one on the found encode
/// block, else software.
pub fn video_encoder(codec: Codec, caps: crate::MediaCaps) -> (&'static str, Option<Accel>) {
    let pick = |e: fn(&Table) -> Encoders| {
        let found = accel(caps);
        ALL.iter()
            .filter_map(|t| e(t).hardware)
            .find(|(a, _)| Some(*a) == found)
            .map(|(a, name)| (name, Some(a)))
            .unwrap_or((e(current()).software, None))
    };
    match codec {
        Codec::H264 => pick(|t| t.h264),
        Codec::Hevc => pick(|t| t.hevc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaCaps;

    #[test]
    fn linux_keeps_bench_choices() {
        assert_eq!(LINUX.camera, "v4l2src");
        assert_eq!(LINUX.audio_in, "pipewiresrc");
        assert_eq!(LINUX.screen, "pipewiresrc");
        assert_eq!(LINUX.accel_probe, ["vapostproc", "vajpegdec"]);
        let va = MediaCaps {
            va: true,
            ..Default::default()
        };
        assert_eq!(
            video_encoder(Codec::H264, va),
            ("vah264enc", Some(Accel::Va))
        );
        assert_eq!(
            video_encoder(Codec::Hevc, va),
            ("vah265enc", Some(Accel::Va))
        );
        assert_eq!(
            video_encoder(Codec::H264, MediaCaps::default()),
            ("x264enc", None)
        );
        assert_eq!(
            video_encoder(Codec::Hevc, MediaCaps::default()),
            ("x265enc", None)
        );
    }

    #[test]
    fn macos_rows_are_avfoundation_coreaudio_videotoolbox() {
        assert_eq!(MACOS.camera, "avfvideosrc");
        assert_eq!(MACOS.audio_in, "osxaudiosrc");
        let vt = MediaCaps {
            videotoolbox: true,
            ..Default::default()
        };
        assert_eq!(
            video_encoder(Codec::H264, vt),
            ("vtenc_h264_hw", Some(Accel::VideoToolbox))
        );
        assert_eq!(
            video_encoder(Codec::Hevc, vt),
            ("vtenc_h265_hw", Some(Accel::VideoToolbox))
        );
    }

    #[test]
    fn windows_rows_exist_and_encode_in_software_until_phase_4() {
        assert_eq!(WINDOWS.camera, "mfvideosrc");
        assert_eq!(WINDOWS.audio_in, "wasapi2src");
        assert_eq!(WINDOWS.h264.hardware, None);
        assert!(WINDOWS.accel_probe.is_empty());
    }

    #[test]
    fn every_os_has_a_table() {
        for os in [Os::Linux, Os::MacOs, Os::Windows] {
            assert_eq!(table(os).os, os);
        }
        assert_eq!(current().os, Os::CURRENT);
    }
}

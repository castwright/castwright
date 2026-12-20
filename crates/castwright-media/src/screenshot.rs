// SPDX-License-Identifier: AGPL-3.0-or-later
//! A still from a source: its latest frame, scaled and encoded as PNG or JPEG. For
//! obs-websocket's `GetSourceScreenshot`, which tools such as an automatic scene switcher use
//! to watch a camera.
//!
//! The frame is the one the compositor would take next (a mailbox sample, or a browser view's
//! shared-memory frame), so a screenshot costs the source nothing. Encoding runs in a
//! pipeline of its own; JPEG encoders stay running between frames, so a
//! preview stream doesn't build one per frame.

use std::sync::Mutex;
use std::time::Duration;

use castwright_core::frame_shm::FrameReader;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::frames::{FrameSource, Mailbox};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    /// From an obs-websocket `imageFormat` (`png`, `jpg`, `jpeg`), case ignored.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            _ => None,
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// What to make. A missing width or height follows the frame's aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shot {
    pub format: ImageFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// JPEG quality 0–100; `None` for the encoder's default. PNG ignores it.
    pub quality: Option<u8>,
}

/// How long encoding one frame may take.
const ENCODE_TIMEOUT: Duration = Duration::from_secs(5);

/// The latest frame from `src`, encoded as `shot` asks.
pub fn screenshot(src: &FrameSource, shot: Shot) -> Result<Vec<u8>, String> {
    encode(&sample_of(src)?, shot)
}

/// The latest frame from `src` scaled to `width`×`height`, as tightly packed RGB: what
/// auto switching (#415) measures. The pipeline stays running between looks.
pub fn rgb(src: &FrameSource, width: u32, height: u32) -> Result<Vec<u8>, String> {
    gst::init().map_err(|e| format!("GStreamer init: {e}"))?;
    let sample = sample_of(src)?;
    let caps = sample.caps().ok_or("frame has no format")?.to_owned();
    let raw = kept(&sample, caps, width, height, "RGB", "identity".into())?;
    // GStreamer pads each RGB row to 4 bytes.
    let (row, stride) = (width as usize * 3, (width as usize * 3 + 3) & !3);
    if raw.len() < stride * (height as usize - 1) + row {
        return Err("short frame".into());
    }
    Ok(raw
        .chunks(stride)
        .take(height as usize)
        .flat_map(|r| &r[..row])
        .copied()
        .collect())
}

fn sample_of(src: &FrameSource) -> Result<gst::Sample, String> {
    Ok(match src {
        FrameSource::Mailbox(mb) => latest(mb)?,
        FrameSource::Shm(path) => shm_sample(path)?,
        // A GPU-painted view's frame, read back from the engine's copy; before it has one
        // (or once its helper is on the CPU), its frame file.
        #[cfg(unix)]
        FrameSource::BrowserGpu { shm, feed } => match feed.still() {
            Some((w, h, pixels)) => bgra_sample(w, h, pixels),
            None => shm_sample(shm)?,
        },
    })
}

fn shm_sample(path: &std::path::Path) -> Result<gst::Sample, String> {
    let r = FrameReader::open(path).map_err(|e| format!("no frame: {e}"))?;
    let mut pixels = Vec::new();
    // A writer that laps the read mid-copy leaves it torn: try again.
    if !(0..3).any(|_| r.read(&mut pixels).is_some()) {
        return Err("no frame yet".into());
    }
    Ok(bgra_sample(r.width, r.height, pixels))
}

fn bgra_sample(width: u32, height: u32, pixels: Vec<u8>) -> gst::Sample {
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(0, 1))
        .build();
    gst::Sample::builder()
        .buffer(&gst::Buffer::from_mut_slice(pixels))
        .caps(&caps)
        .build()
}

/// The size of `src`'s latest frame, before any crop or rotation; `None` until it has one.
pub fn frame_size(src: &FrameSource) -> Option<(u32, u32)> {
    match src {
        FrameSource::Mailbox(mb) => {
            let sample = mb.lock().unwrap().clone()?;
            // Read the fields, not a `VideoInfo`: DMA-BUF caps (`DMA_DRM`) don't parse as one.
            let st = sample.caps()?.structure(0)?;
            let w = st.get::<i32>("width").ok()?;
            let h = st.get::<i32>("height").ok()?;
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        }
        FrameSource::Shm(path) => shm_size(path),
        #[cfg(unix)]
        FrameSource::BrowserGpu { shm, feed } => feed.size().or_else(|| shm_size(shm)),
    }
}

fn shm_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let r = FrameReader::open(path).ok()?;
    (r.width > 0 && r.height > 0).then_some((r.width, r.height))
}

fn latest(mb: &Mailbox) -> Result<gst::Sample, String> {
    mb.lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "no frame yet".into())
}

/// The output size: what was asked, with a missing side following the frame's aspect ratio.
pub fn fit(frame: (u32, u32), width: Option<u32>, height: Option<u32>) -> (u32, u32) {
    let (fw, fh) = (frame.0.max(1) as u64, frame.1.max(1) as u64);
    let even = |v: u64| (v.max(2) as u32 + 1) & !1;
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, even(w as u64 * fh / fw)),
        (None, Some(h)) => (even(h as u64 * fw / fh), h),
        (None, None) => (frame.0, frame.1),
    }
}

/// Encode a tightly packed RGBA picture as `shot` asks (a scene still, say).
pub fn encode_rgba(rgba: Vec<u8>, width: u32, height: u32, shot: Shot) -> Result<Vec<u8>, String> {
    gst::init().map_err(|e| format!("GStreamer init: {e}"))?;
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "RGBA")
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(0, 1))
        .build();
    let sample = gst::Sample::builder()
        .buffer(&gst::Buffer::from_mut_slice(rgba))
        .caps(&caps)
        .build();
    encode(&sample, shot)
}

fn encode(sample: &gst::Sample, shot: Shot) -> Result<Vec<u8>, String> {
    gst::init().map_err(|e| format!("GStreamer init: {e}"))?;
    let caps = sample.caps().ok_or("frame has no format")?.to_owned();
    let s = caps.structure(0).ok_or("frame has no format")?;
    let size = |f: &str| s.get::<i32>(f).ok().filter(|v| *v > 0).map(|v| v as u32);
    let (w, h) = (
        size("width").ok_or("frame has no width")?,
        size("height").ok_or("frame has no height")?,
    );
    let (ow, oh) = fit((w, h), shot.width, shot.height);
    match shot.format {
        // pngenc ends its stream after one frame, so a PNG gets a pipeline of its own.
        ImageFormat::Png => {
            let enc = Encoder::new(&caps, ow, oh, "RGB", "pngenc")?;
            enc.push_buffer(sample, 0)?;
            let _ = enc.src.end_of_stream();
            enc.pull()
        }
        ImageFormat::Jpeg => jpeg(sample, caps, ow, oh, shot.quality),
    }
}

/// What a kept encoder was built for: the frames it takes, the size and the encoder.
type JpegKey = (String, u32, u32, String);

/// JPEG encoders (and auto switching's raw RGB look) kept running between frames. The
/// preview asks for ten frames a second at one size, and building a pipeline for each cost
/// the engine half a core on the G11.
static JPEGS: Mutex<Vec<(JpegKey, Encoder)>> = Mutex::new(Vec::new());

/// How many idle encoders to keep: a few previews, a screenshot tool and auto switching.
const KEEP_JPEGS: usize = 5;

fn jpeg(
    sample: &gst::Sample,
    caps: gst::Caps,
    ow: u32,
    oh: u32,
    quality: Option<u8>,
) -> Result<Vec<u8>, String> {
    let jpegenc = match quality {
        Some(q) => format!("jpegenc quality={}", q.min(100)),
        None => "jpegenc".into(),
    };
    // Full-range BT.601, what JPEG (JFIF) decoders assume. Left alone, videoconvert keeps the
    // program's limited range (or picks it for an RGB picture), and every preview and still
    // came out with grey blacks and dull whites.
    kept(sample, caps, ow, oh, JPEG_YUV, jpegenc)
}

/// The YUV a JPEG is made from: I420, full range, BT.601 (`range:matrix:transfer:primaries`).
const JPEG_YUV: &str = "I420,colorimetry=1:4:0:0";

/// `sample` through a kept `format` + `encoder` pipeline at `ow`×`oh`.
fn kept(
    sample: &gst::Sample,
    caps: gst::Caps,
    ow: u32,
    oh: u32,
    format: &str,
    encoder: String,
) -> Result<Vec<u8>, String> {
    let key: JpegKey = (caps.to_string(), ow, oh, encoder);
    let kept = {
        let mut jpegs = JPEGS.lock().unwrap();
        jpegs
            .iter()
            .position(|(k, _)| *k == key)
            .map(|i| jpegs.remove(i).1)
    };
    let mut enc = match kept {
        Some(enc) => enc,
        None => Encoder::new(&caps, ow, oh, format, &key.3)?,
    };
    enc.frames += 1;
    enc.push_buffer(sample, enc.frames)?;
    // An encoder that failed is dropped, not kept: the next frame builds a fresh one.
    let jpeg = enc.pull()?;
    let mut jpegs = JPEGS.lock().unwrap();
    jpegs.push((key, enc));
    if jpegs.len() > KEEP_JPEGS {
        jpegs.remove(0); // the least recently used
    }
    Ok(jpeg)
}

/// `appsrc ! videoscale ! videoconvert ! encoder ! appsink`, scaling first so the colour
/// conversion runs on the small picture, not the full canvas.
struct Encoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    out: gst_app::AppSink,
    frames: u64,
}

impl Encoder {
    fn new(
        caps: &gst::Caps,
        ow: u32,
        oh: u32,
        format: &str,
        encoder: &str,
    ) -> Result<Self, String> {
        let desc = format!(
            "appsrc name=src ! videoscale \
             ! video/x-raw,width={ow},height={oh},pixel-aspect-ratio=1/1 \
             ! videoconvert ! video/x-raw,format={format} \
             ! {encoder} ! appsink name=out sync=false"
        );
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| format!("encoder: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "encoder isn't a pipeline")?;
        let src = pipeline
            .by_name("src")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .ok_or("encoder has no source")?;
        let out = pipeline
            .by_name("out")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("encoder has no sink")?;
        src.set_caps(Some(caps));
        src.set_format(gst::Format::Time);
        let enc = Self {
            pipeline,
            src,
            out,
            frames: 0,
        };
        enc.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("encoder won't run: {e}"))?;
        Ok(enc)
    }

    /// Pushes `sample`'s frame as frame `n`: timestamps only ever go forward.
    fn push_buffer(&self, sample: &gst::Sample, n: u64) -> Result<(), String> {
        let mut buf = sample.buffer().ok_or("frame has no data")?.copy();
        {
            let b = buf.make_mut();
            b.set_pts(gst::ClockTime::from_mseconds(n * 100));
            b.set_dts(gst::ClockTime::NONE);
            b.set_duration(gst::ClockTime::NONE);
        }
        self.src
            .push_buffer(buf)
            .map(|_| ())
            .map_err(|e| format!("encoder refused the frame: {e}"))
    }

    fn pull(&self) -> Result<Vec<u8>, String> {
        let encoded = self
            .out
            .try_pull_sample(gst::ClockTime::from_mseconds(
                ENCODE_TIMEOUT.as_millis() as u64
            ))
            .ok_or_else(|| {
                self.pipeline
                    .bus()
                    .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
                    .and_then(|m| match m.view() {
                        gst::MessageView::Error(e) => {
                            Some(format!("encoding failed: {}", e.error()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| "encoding timed out".into())
            })?;
        let map = encoded
            .buffer()
            .ok_or("encoder gave no data")?
            .map_readable()
            .map_err(|_| "encoder data unreadable")?;
        Ok(map.as_slice().to_vec())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn mailbox(format: &str, w: i32, h: i32) -> FrameSource {
        gst::init().unwrap();
        let bpp = if format == "BGRA" { 4 } else { 3 };
        let len = if format == "NV12" {
            (w * h * 3 / 2) as usize
        } else {
            (w * h * bpp) as usize
        };
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", format)
            .field("width", w)
            .field("height", h)
            .field("framerate", gst::Fraction::new(30, 1))
            .build();
        let sample = gst::Sample::builder()
            .buffer(&gst::Buffer::from_mut_slice(vec![128u8; len]))
            .caps(&caps)
            .build();
        FrameSource::Mailbox(Arc::new(Mutex::new(Some(sample))))
    }

    fn png_size(png: &[u8]) -> (u32, u32) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let be = |i: usize| u32::from_be_bytes(png[i..i + 4].try_into().unwrap());
        (be(16), be(20))
    }

    #[test]
    fn a_camera_frame_comes_out_as_a_png_at_the_size_asked() {
        let shot = Shot {
            format: ImageFormat::Png,
            width: Some(320),
            height: None,
            quality: None,
        };
        let png = screenshot(&mailbox("NV12", 1920, 1080), shot).unwrap();
        assert_eq!(png_size(&png), (320, 180));
    }

    #[test]
    fn an_overlay_frame_comes_out_as_a_jpeg() {
        let shot = Shot {
            format: ImageFormat::Jpeg,
            width: None,
            height: None,
            quality: Some(70),
        };
        let jpg = screenshot(&mailbox("BGRA", 64, 48), shot).unwrap();
        assert_eq!(&jpg[..3], b"\xff\xd8\xff", "JPEG start-of-image");
    }

    #[test]
    fn a_kept_jpeg_encoder_makes_every_frame_and_follows_size_changes() {
        let src = mailbox("BGRA", 1920, 1080);
        let shot = |w| Shot {
            format: ImageFormat::Jpeg,
            width: Some(w),
            height: None,
            quality: Some(61),
        };
        for _ in 0..5 {
            let jpg = screenshot(&src, shot(640)).unwrap();
            assert_eq!(&jpg[..3], b"\xff\xd8\xff");
        }
        let small = screenshot(&src, shot(160)).unwrap();
        let big = screenshot(&src, shot(640)).unwrap();
        assert!(
            small.len() < big.len(),
            "a smaller picture is a smaller file"
        );
        let kept = JPEGS.lock().unwrap();
        assert!(kept.len() <= KEEP_JPEGS);
        assert!(
            kept.iter()
                .any(|((_, w, _, e), _)| *w == 640 && e == "jpegenc quality=61")
        );
    }

    /// A whole frame of one colour: limited-range NV12 (as the program tap sends it) or RGBA.
    fn solid(format: &str, w: i32, h: i32, y_or_rgb: [u8; 3]) -> FrameSource {
        gst::init().unwrap();
        let (data, colorimetry) = if format == "NV12" {
            let (wh, [y, u, v]) = ((w * h) as usize, y_or_rgb);
            let mut d = vec![y; wh];
            d.extend([u, v].repeat(wh / 4));
            (d, "bt709")
        } else {
            let [r, g, b] = y_or_rgb;
            ([r, g, b, 255].repeat((w * h) as usize), "sRGB")
        };
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", format)
            .field("width", w)
            .field("height", h)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("colorimetry", colorimetry)
            .build();
        let sample = gst::Sample::builder()
            .buffer(&gst::Buffer::from_mut_slice(data))
            .caps(&caps)
            .build();
        FrameSource::Mailbox(Arc::new(Mutex::new(Some(sample))))
    }

    /// The middle pixel of a JPEG, decoded the way a browser or Qt would (as full range).
    fn middle_rgb(jpg: &[u8]) -> [u8; 3] {
        let p = gst::parse::launch(
            "appsrc name=src caps=image/jpeg ! jpegdec ! videoconvert \
             ! video/x-raw,format=RGB ! appsink name=out sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let out = p
            .by_name("out")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_slice(jpg.to_vec()))
            .unwrap();
        let _ = src.end_of_stream();
        let sample = out
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .unwrap();
        let s = sample.caps().unwrap().structure(0).unwrap().to_owned();
        let (w, h) = (
            s.get::<i32>("width").unwrap(),
            s.get::<i32>("height").unwrap(),
        );
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let stride = (w as usize * 3).next_multiple_of(4);
        let i = (h as usize / 2) * stride + (w as usize / 2) * 3;
        let px = [map[i], map[i + 1], map[i + 2]];
        drop(map);
        p.set_state(gst::State::Null).unwrap();
        px
    }

    #[test]
    fn a_jpeg_keeps_true_black_and_white_from_the_program_and_from_rgb() {
        let shot = Shot {
            format: ImageFormat::Jpeg,
            width: Some(160),
            height: None,
            quality: Some(95),
        };
        let near = |got: [u8; 3], want: u8| got.iter().all(|v| v.abs_diff(want) <= 3);
        for (name, src, want) in [
            ("program black", solid("NV12", 320, 180, [16, 128, 128]), 0),
            (
                "program white",
                solid("NV12", 320, 180, [235, 128, 128]),
                255,
            ),
            ("RGBA black", solid("RGBA", 320, 180, [0, 0, 0]), 0),
            ("RGBA white", solid("RGBA", 320, 180, [255, 255, 255]), 255),
        ] {
            let got = middle_rgb(&screenshot(&src, shot).unwrap());
            assert!(near(got, want), "{name}: {got:?}, not {want} (washed out?)");
        }
    }

    #[test]
    fn a_look_is_tightly_packed_rgb() {
        let src = mailbox("NV12", 1920, 1080);
        for (w, h) in [(160, 90), (161, 90)] {
            let rgb = rgb(&src, w, h).unwrap();
            assert_eq!(rgb.len(), (w * h * 3) as usize);
            // Mid grey in, (near) grey out.
            assert!(
                rgb.iter().all(|v| (100..160).contains(v)),
                "{:?}",
                &rgb[..6]
            );
        }
    }

    #[test]
    fn a_source_without_a_frame_says_so() {
        let src = FrameSource::Mailbox(Arc::default());
        let shot = Shot {
            format: ImageFormat::Png,
            width: None,
            height: None,
            quality: None,
        };
        assert_eq!(screenshot(&src, shot).unwrap_err(), "no frame yet");
    }

    #[test]
    fn a_missing_side_keeps_the_aspect_ratio() {
        assert_eq!(fit((1920, 1080), Some(640), None), (640, 360));
        assert_eq!(fit((1920, 1080), None, Some(360)), (640, 360));
        assert_eq!(fit((1920, 1080), Some(100), Some(100)), (100, 100));
        assert_eq!(fit((1920, 1080), None, None), (1920, 1080));
        assert_eq!(
            fit((1920, 1080), Some(330), None),
            (330, 186),
            "even, for I420"
        );
    }

    #[test]
    fn formats_parse_like_obs() {
        assert_eq!(ImageFormat::parse("PNG"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::parse("jpg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("jpeg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("webp"), None);
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! Castwright's media layer: GStreamer pipelines for sources, the compositor and outputs,
//! each wrapped as a supervised [`Unit`](castwright_core::unit::Unit).
//!
//! GStreamer support is behind the `gst` feature (on for Linux builds of the engine).

use std::path::Path;

use castwright_core::model::{Codec, Source, SourceKind, V4l2Format, parse_color};

pub mod app_audio;
pub mod audio_devices;
pub mod browser;
#[cfg(all(feature = "gst", unix))]
pub mod browser_gpu;
#[cfg(feature = "gst")]
pub mod clips;
#[cfg(feature = "gst")]
pub mod compositor;
pub mod drift;
pub mod dynamics;
pub mod elements;
#[cfg(feature = "gst")]
pub mod frames;
pub mod guest;
pub mod host;
pub mod inter_audio;
#[cfg(feature = "gst")]
pub mod lut;
#[cfg(feature = "gst")]
pub mod mixer;
#[cfg(feature = "gst")]
pub mod output;
#[cfg(feature = "gst")]
pub mod pipeline;
pub mod pixy_hid;
#[cfg(feature = "gst")]
pub mod program_tap;
pub mod radio;
#[cfg(feature = "gst")]
pub mod record_pause;
pub mod rtsp;
#[cfg(feature = "gst")]
pub mod scene_still;
#[cfg(feature = "gst")]
pub mod screenshot;
#[cfg(feature = "gst")]
pub mod srt;
#[cfg(feature = "gst")]
pub mod still;
#[cfg(feature = "gst")]
pub mod text;
#[cfg(feature = "gst")]
pub mod uploads;
pub mod v4l2_controls;
#[cfg(target_os = "linux")]
pub mod v4l2_native;
#[cfg(all(feature = "gst", target_os = "linux"))]
pub mod va;
#[cfg(feature = "gst")]
pub mod wgpu_compositor;
#[cfg(feature = "gst")]
pub mod window_capture;

/// What this machine's GStreamer can do, which decides how pipelines are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaCaps {
    /// VA-API elements (`vapostproc`, `vajpegdec`, `vah265dec`, …) are available. On the G11
    /// they are; on CI runners they aren't, and pipelines fall back to software.
    pub va: bool,
    /// MJPEG cameras decode on VA (`vajpegdec`) too. Off unless `CASTWRIGHT_VA_JPEG=1`: on the
    /// G11 (Raven) the PIXY's MJPEG through `vajpegdec` hung the VCN twice, needing a power-off
    /// (castwright/castwright#186), so MJPEG decodes with libjpeg by default.
    pub va_jpeg: bool,
    /// SRT cameras (the Mevo) decode on VA the way OBS does: the decoder hands frames over in
    /// system memory and nothing else in the source host touches VA (castwright/castwright#404).
    /// Kept when `CASTWRIGHT_SOURCE_VA=off` takes the rest of the sources off VA. Off unless
    /// `CASTWRIGHT_SRT_VA_DECODE=1`, and leave it off on the G11 (Raven): handing a decoded
    /// surface over in system memory still has Mesa copy it on the gfx ring, and that hung the
    /// ring from the Mevo's source host twice on 2026-12-20/21, once 7 min into a run
    /// (castwright/castwright#757).
    pub va_decode: bool,
    /// VA-decoded frames stay on the GPU and reach the compositor as linear NV12 DMA-BUFs,
    /// for the wgpu compositor to import.
    pub dmabuf: bool,
    /// VideoToolbox's hardware encoders (`vtenc_h264_hw`, …) are available: Macs.
    pub videotoolbox: bool,
}

impl MediaCaps {
    /// Probe the installed GStreamer plugins.
    #[cfg(feature = "gst")]
    pub fn detect() -> Self {
        let _ = gstreamer::init();
        let has = |name: &str| gstreamer::ElementFactory::find(name).is_some();
        // This OS's encode block, by its table's probe elements (#352): VA on Linux,
        // VideoToolbox on macOS, none yet on Windows.
        let t = elements::current();
        let found = !t.accel_probe.is_empty() && t.accel_probe.iter().all(|e| has(e));
        let on = |a| found && t.accel == Some(a);
        let va = on(elements::Accel::Va);
        Self {
            va,
            va_jpeg: va && env_opt_in("CASTWRIGHT_VA_JPEG"),
            va_decode: va && env_opt_in(SRT_VA_DECODE_ENV),
            dmabuf: false,
            // The `_hw` elements exist on every Mac, but a Mac without an encode block for
            // VideoToolbox (some Intel Macs, VMs) fails them at the first frame: try one.
            videotoolbox: on(elements::Accel::VideoToolbox)
                && encodes("vtenc_h264_hw", std::time::Duration::from_secs(5)),
        }
    }
}

/// Whether `encoder` encodes a couple of small frames within `timeout`.
#[cfg(feature = "gst")]
fn encodes(encoder: &str, timeout: std::time::Duration) -> bool {
    use gstreamer::prelude::*;
    let desc = format!(
        "videotestsrc num-buffers=3 ! video/x-raw,format=NV12,width=320,height=240,framerate=30/1 \
         ! {encoder} ! fakesink"
    );
    let Ok(p) = gstreamer::parse::launch(&desc) else {
        return false;
    };
    let Some(bus) = p.bus() else {
        return false;
    };
    if p.set_state(gstreamer::State::Playing).is_err() {
        let _ = p.set_state(gstreamer::State::Null);
        return false;
    }
    let ok = matches!(
        bus.timed_pop_filtered(
            gstreamer::ClockTime::from_nseconds(timeout.as_nanos() as u64),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        )
        .map(|m| m.type_()),
        Some(gstreamer::MessageType::Eos)
    );
    let _ = p.set_state(gstreamer::State::Null);
    ok
}

/// Whether the environment variable `name` switches an opt-in on (`1`, `true`, `yes`, `on`).
/// Used for `CASTWRIGHT_VA_JPEG` and `CASTWRIGHT_VA_DMABUF` (castwright/castwright#186).
pub fn env_opt_in(name: &str) -> bool {
    opted_in(std::env::var(name).ok().as_deref())
}

fn opted_in(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Whether the environment variable `name` switches something off (`0`, `false`, `no`,
/// `off`). Unset or anything else leaves it on.
pub fn env_opt_out(name: &str) -> bool {
    opted_out(std::env::var(name).ok().as_deref())
}

fn opted_out(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// Turns the wgpu compositor's VA output frames off: `CASTWRIGHT_COMPOSITOR_VA=off`.
pub const COMPOSITOR_VA_ENV: &str = "CASTWRIGHT_COMPOSITOR_VA";

/// Whether the wgpu compositor may render the program into VA output frames, DMA-BUFs the
/// encoders read in place. It follows the encoders: only when they're VA too
/// ([`MediaCaps::va`], the same test [`output::encoder_element`] makes). A software encode
/// (`videoconvert ! x264enc`) can't take DMA-BUF caps, so the program is read back instead
/// (castwright/castwright#294). `CASTWRIGHT_COMPOSITOR_VA=off` keeps the compositor off VA
/// entirely, for test rigs on the G11 (castwright/castwright#186).
pub fn compositor_va(caps: MediaCaps) -> bool {
    compositor_va_with(caps, std::env::var(COMPOSITOR_VA_ENV).ok().as_deref())
}

fn compositor_va_with(caps: MediaCaps, switch: Option<&str>) -> bool {
    caps.va && !opted_out(switch)
}

/// Takes the sources off VA-API: `CASTWRIGHT_SOURCE_VA=off`.
pub const SOURCE_VA_ENV: &str = "CASTWRIGHT_SOURCE_VA";

/// The caps sources are built with. `CASTWRIGHT_SOURCE_VA=off` keeps every source off VA-API:
/// SRT cameras decode with libav (`avdec_h265`, `avdec_h264`) and window captures and camera
/// frames convert with `videoconvert`, so no source host opens a VA context. The encoders and
/// the compositor keep VA ([`compositor_va`] reads the engine's own caps). On the G11 (Raven)
/// a source host's VA context hung the gfx ring on 2026-12-09 (castwright/castwright#186).
/// Opts SRT cameras into VA decode with system-memory output ([`MediaCaps::va_decode`]).
pub const SRT_VA_DECODE_ENV: &str = "CASTWRIGHT_SRT_VA_DECODE";

pub fn source_caps(caps: MediaCaps) -> MediaCaps {
    source_caps_with(caps, std::env::var(SOURCE_VA_ENV).ok().as_deref())
}

fn source_caps_with(caps: MediaCaps, switch: Option<&str>) -> MediaCaps {
    if opted_out(switch) {
        MediaCaps {
            va: false,
            va_jpeg: false,
            dmabuf: false,
            // VA decode to system memory isn't what hung (#404): it has its own switch.
            va_decode: caps.va_decode,
            ..caps
        }
    } else {
        caps
    }
}

/// The inter-pipeline channel a source's audio goes out on. The mixer reads it with
/// `interaudiosrc`, which plays silence while nothing's sending — a dead mic is a silent strip,
/// never a stalled mix.
pub fn audio_channel(source_id: &str) -> String {
    format!("cw-audio-{source_id}")
}

/// What the finished mix's channels are named from. Each reader gets its own,
/// `cw-program-audio-<n>`, from a `program_tap::ProgramTap`: two readers on one channel would
/// split the audio between them (#619).
pub const PROGRAM_AUDIO_CHANNEL: &str = "cw-program-audio";

/// The channel a mix bus (#479) goes out on, for its output device.
pub fn bus_channel(bus_id: &str) -> String {
    format!("cw-bus-{bus_id}")
}

/// The mixer's one format: 32-bit float stereo at 48 kHz.
/// What a drift-compensated input is converted to before its rate is adjusted: the mix's
/// sample format and channels at the device's own rate.
const DRIFT_CAPS: &str = "audio/x-raw,format=F32LE,layout=interleaved,channels=2";

pub const MIX_CAPS: &str = "audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=2";

/// How an audio source ends: the mix format, a tap, then the source's inter-pipeline channel.
///
/// A live source (a mic) is paced by its device, so its sink is unsynced: a synced
/// `interaudiosink` drops every buffer that arrives a little late, which chopped the bench mic
/// into ~20 silent gaps a second. A file has nothing pacing it but the clock, so its sink stays
/// synced — unsynced, the bench's music decoded at ~400× real time, and the CPU it burned
/// dragged the program down to 20 fps.
///
/// In a source host the audio leaves through `cw-out`, an appsink whose samples go to the
/// engine, which feeds them into the same channel.
fn audio_tail(source: &Source, live: bool, hosted: bool) -> String {
    if hosted {
        return format!(
            "audioconvert ! audioresample ! {MIX_CAPS} ! identity name=cw-tap silent=true ! appsink name=cw-out sync={}",
            !live
        );
    }
    format!(
        "audioconvert ! audioresample ! {MIX_CAPS} ! identity name=cw-tap silent=true ! interaudiosink sync={} channel={}",
        !live,
        audio_channel(source.id.as_str())
    )
}

/// How a source pipeline ends: a tap the unit counts frames at, then `cw-out`, which keeps
/// only the latest frame for the compositor. Frames leave in system memory unless they're VA
/// DMA-BUFs the wgpu compositor imports. Not VA compositing: radeonsi's ignores per-pixel alpha
/// (Phase 1 finding, castwright/castwright#37).
#[derive(Clone, Copy)]
struct Tail {
    /// Keep an alpha channel (logos, overlays, colours) — BGRA instead of NV12.
    alpha: bool,
    /// Play in real time (files). Live sources already arrive in real time.
    sync: bool,
    /// The frames before the tail are VA surfaces (hardware decoders): download them.
    from_va: bool,
}

/// [`tail`], with VA frames left on the GPU as DMA-BUFs when `caps` says to.
fn tail_for(t: Tail, caps: MediaCaps) -> String {
    if t.from_va && !t.alpha && caps.dmabuf {
        // Linear NV12 (a DMA_DRM format with no modifier suffix is linear), the layout the
        // wgpu compositor imports. The appsink offers VideoMeta, without which VA won't export.
        format!(
            "vapostproc ! video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12 \
             ! identity name=cw-tap silent=true ! appsink name=cw-out max-buffers=1 drop=true sync={}",
            t.sync
        )
    } else {
        tail(t)
    }
}

fn tail(t: Tail) -> String {
    let format = if t.alpha { "BGRA" } else { "NV12" };
    let convert = if t.from_va {
        "vapostproc"
    } else {
        "videoconvert"
    };
    format!(
        "{convert} ! video/x-raw,format={format} ! identity name=cw-tap silent=true \
         ! appsink name=cw-out max-buffers=1 drop=true sync={}",
        t.sync
    )
}

const SYSTEM: Tail = Tail {
    alpha: false,
    sync: false,
    from_va: false,
};
const SYSTEM_ALPHA: Tail = Tail {
    alpha: true,
    sync: false,
    from_va: false,
};
const FROM_VA: Tail = Tail {
    alpha: false,
    sync: false,
    from_va: true,
};

/// File extensions treated as audio-only media.
const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac"];

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// A `file://` URI for an absolute path, percent-encoding anything outside the unreserved set.
pub fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Quote a value for `gst-launch` syntax.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The names that mean "whatever the system is playing": the default output's monitor, by
/// PulseAudio's names for it.
pub const DEFAULT_MONITOR_NAMES: [&str; 2] = ["@DEFAULT_MONITOR@", "@DEFAULT_SINK@.monitor"];

/// What a `pipewire-audio` source's `node` names.
#[derive(Debug, PartialEq, Eq)]
pub enum AudioTarget<'a> {
    /// An input node (a mic, a capture card), by its node name.
    Input(&'a str),
    /// What an output (sink) plays, from its `….monitor` name. PipeWire has no node by that
    /// name: the monitor ports belong to the sink, so the stream targets the sink and asks to
    /// capture it.
    Output(&'a str),
    /// What the default output plays, following it when it changes.
    DefaultOutput,
}

pub fn audio_target(node: &str) -> AudioTarget<'_> {
    if DEFAULT_MONITOR_NAMES.contains(&node) {
        return AudioTarget::DefaultOutput;
    }
    match node.strip_suffix(".monitor") {
        Some(sink) if !sink.is_empty() => AudioTarget::Output(sink),
        _ => AudioTarget::Input(node),
    }
}

fn pipewire_audio_src(node: &str) -> String {
    // A named node must fail when it's missing, not silently capture the default one
    // (dont-fallback), and must not move to another device later (dont-reconnect).
    const PINNED: &str = "node.dont-fallback=true,node.dont-reconnect=true";
    // Left to itself the stream often negotiates two buffers. Then any cycle where the engine
    // is a beat late handing one back is lost: a quarter or more of the audio on some starts,
    // heard as ~10 ms dropouts (#628). Eight is plenty of slack at 512-frame quanta.
    const POOL: &str = "min-buffers=8";
    match audio_target(node) {
        AudioTarget::Input(n) => format!(
            "pipewiresrc target-object={} do-timestamp=true {POOL} on-disconnect=error \
             stream-properties=\"props,{PINNED}\"",
            quoted(n)
        ),
        AudioTarget::Output(sink) => format!(
            "pipewiresrc target-object={} do-timestamp=true {POOL} on-disconnect=error \
             stream-properties=\"props,stream.capture.sink=true,{PINNED}\"",
            quoted(sink)
        ),
        // No target: PipeWire links it to the default output and moves it when that changes.
        AudioTarget::DefaultOutput => format!(
            "pipewiresrc do-timestamp=true {POOL} \
             stream-properties=\"props,stream.capture.sink=true\""
        ),
    }
}

/// The mixer an `app-audio` source's capture and its silence meet in.
const APP_MIX: &str = "cw-appmix";

/// An `app-audio` source's pipeline on `os`, before its tail (#481). Linux only: macOS per-app
/// capture comes with Phase 3.
///
/// Its PipeWire capture stream never connects on its own: the engine links the app's
/// streams to it ([`app_audio`]), into its two ports, `FL` and `FR`. Mixed with generated silence, so the strip keeps running
/// (silent, not stalled) while nothing's linked or the app is paused, and the pipeline never
/// changes as the app's streams come and go. Run on the system clock (see
/// [`app_audio_setup`]): the capture's own clock stands still while nothing drives it.
fn app_audio_src(os: elements::Os, source_id: &str) -> Option<String> {
    if os != elements::Os::Linux {
        return None;
    }
    let node = app_audio::capture_node(source_id);
    Some(app_audio_mix(&format!(
        "pipewiresrc autoconnect=false client-name={node} do-timestamp=true min-buffers=8 \
         stream-properties=\"props,node.name={node},node.autoconnect=false,\
         node.always-process=true\" ! audio/x-raw,channels=2"
    )))
}

/// [`app_audio_src`] around any `capture`: the mix with silence, ending in the mixer's
/// format, for the tail to follow. Tests put generated sound where the PipeWire capture goes.
fn app_audio_mix(capture: &str) -> String {
    // A capture pad that has never had data is ignored, and one that stops is waited for only
    // as long as `latency`, so neither holds the mix up.
    format!(
        "audiotestsrc is-live=true wave=silence samplesperbuffer=480 ! {MIX_CAPS} ! {APP_MIX}. \
         {capture} ! audioconvert ! audioresample ! {MIX_CAPS} \
         ! queue max-size-buffers=0 max-size-bytes=0 max-size-time=200000000 leaky=downstream \
         ! {APP_MIX}. \
         audiomixer name={APP_MIX} ignore-inactive-pads=true latency=30000000 ! {MIX_CAPS}"
    )
}

/// Run an `app-audio` pipeline on the system clock: a PipeWire stream that nothing drives
/// yet has a clock that stands still, and the silence would wait on it.
#[cfg(feature = "gst")]
fn app_audio_setup(pipeline: &gstreamer::Pipeline) -> Result<(), String> {
    use gstreamer::prelude::*;
    pipeline.use_clock(Some(&gstreamer::SystemClock::obtain()));
    Ok(())
}

fn raw_caps(width: Option<u32>, height: Option<u32>, fps: Option<u32>) -> String {
    let mut c = String::new();
    if let Some(w) = width {
        c.push_str(&format!(",width={w}"));
    }
    if let Some(h) = height {
        c.push_str(&format!(",height={h}"));
    }
    if let Some(f) = fps {
        c.push_str(&format!(",framerate={f}/1"));
    }
    c
}

/// A `camera` source's capture element and caps on `os` (#356). Linux cameras are `v4l2`
/// sources, so there's none there.
fn camera_src(
    os: elements::Os,
    device_index: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
) -> Option<String> {
    let t = elements::table(os);
    match os {
        elements::Os::MacOs | elements::Os::Windows => Some(format!(
            "{} device-index={} do-timestamp=true ! video/x-raw{}",
            t.camera,
            device_index.unwrap_or(0),
            raw_caps(width, height, fps)
        )),
        elements::Os::Linux => None,
    }
}

/// A `screen` source's capture element on `os` (#357): AVFoundation's screen capture on
/// macOS. Linux screens are `window-capture` (the portal); Windows' comes with Phase 4.
fn screen_src(os: elements::Os, display: Option<u32>, fps: u32, cursor: bool) -> Option<String> {
    match os {
        elements::Os::MacOs => Some(format!(
            "{} capture-screen=true capture-screen-cursor={cursor} device-index={} \
             do-timestamp=true ! video/x-raw,framerate={fps}/1",
            elements::MACOS.screen,
            display.unwrap_or(0)
        )),
        elements::Os::Linux | elements::Os::Windows => None,
    }
}

/// An `audio-input` source's element on `os` (#358): CoreAudio on macOS, by the device's
/// persistent unique ID, or the default input. Linux audio is `pipewire-audio`; Windows'
/// comes with Phase 4.
fn audio_input_src(os: elements::Os, device: Option<&str>) -> Option<String> {
    match os {
        elements::Os::MacOs => Some(match device {
            Some(id) => format!(
                "{} unique-id={} do-timestamp=true",
                elements::MACOS.audio_in,
                quoted(id)
            ),
            None => format!("{} do-timestamp=true", elements::MACOS.audio_in),
        }),
        elements::Os::Linux | elements::Os::Windows => None,
    }
}

/// The GStreamer pipeline description for a source, if this build can run it yet.
/// Every description ends in a tap named `cw-tap` that the unit counts frames at.
pub fn source_pipeline(source: &Source, caps: MediaCaps) -> Option<String> {
    source_pipeline_in(source, caps, false)
}

/// [`source_pipeline`], for a source host when `hosted`.
fn source_pipeline_in(source: &Source, caps: MediaCaps, hosted: bool) -> Option<String> {
    match &source.kind {
        SourceKind::TestPattern {
            pattern,
            width,
            height,
            fps,
        } => Some(format!(
            "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width={width},height={height},framerate={fps}/1 ! {}",
            tail(SYSTEM)
        )),
        SourceKind::V4l2 {
            device,
            format,
            width,
            height,
            fps,
            ..
        } => {
            let dims = raw_caps(*width, *height, *fps);
            let decode = match format {
                // MJPEG webcams (PIXY): libjpeg, unless hardware JPEG decode is opted into
                // (`MediaCaps::va_jpeg`; it hung the G11's VCN, castwright/castwright#186).
                Some(V4l2Format::Mjpeg) if caps.va_jpeg => {
                    format!("image/jpeg{dims} ! jpegparse ! vajpegdec")
                }
                Some(V4l2Format::Mjpeg) => format!("image/jpeg{dims} ! jpegparse ! jpegdec"),
                // Raw formats, including benchhud's BGR24 loopback feeds: converted on the CPU in
                // the tail (radeonsi's VA conversion from BGRx tints the picture green).
                _ => format!("video/x-raw{dims}"),
            };
            let decoded_on_va = matches!(format, Some(V4l2Format::Mjpeg)) && caps.va_jpeg;
            let tail = if decoded_on_va {
                tail_for(FROM_VA, caps)
            } else {
                // Take the colour of every other line as it is, instead of blending each pair.
                // The default sends a 4:2:2 camera (YUY2) down videoconvert's generic path: a
                // 1080p frame took 12.3 ms on the G11, 3.8 ms this way (castwright/castwright#833).
                // Brightness is the same; colour differs at 45 dB, nothing you'd see.
                tail_for(SYSTEM, caps).replacen("videoconvert", "videoconvert chroma-mode=none", 1)
            };
            Some(format!(
                "v4l2src device={device} do-timestamp=true ! {decode} ! queue max-size-buffers=2 leaky=downstream ! {tail}"
            ))
        }
        SourceKind::Srt {
            uri,
            codec,
            latency_ms,
            ..
        } => {
            let (parse, hw, sw) = match codec {
                Codec::Hevc => ("h265parse", "vah265dec", "avdec_h265"),
                Codec::H264 => ("h264parse", "vah264dec", "avdec_h264"),
            };
            // VA decode straight to system memory (`va_decode`, the OBS way), else VA surfaces
            // downloaded by `vapostproc` in the tail, else libav on the CPU.
            let (dec, tail) = if caps.va_decode {
                (format!("{hw} ! video/x-raw"), SYSTEM)
            } else if caps.va {
                (hw.to_string(), FROM_VA)
            } else {
                (sw.to_string(), SYSTEM)
            };
            // A `udp://` uri reads MPEG-TS from a local relay (the bench's mevo-watch copies the
            // camera's SRT feed to UDP for OBS); anything else is an SRT caller.
            // A 4 MiB socket buffer and a queue straight after it: with the 208 KiB default the
            // relay's keyframe bursts overflowed the socket (17k drops in a soak) and the
            // decoder painted the lost packets as green blocks.
            let input = if uri.starts_with("udp://") {
                format!(
                    "udpsrc uri=\"{uri}\" buffer-size=4194304 \
                     ! queue max-size-buffers=0 max-size-bytes=0 max-size-time=1000000000 leaky=downstream"
                )
            } else {
                let sep = if uri.contains('?') { '&' } else { '?' };
                format!("srtsrc name=cw-srt uri=\"{uri}{sep}mode=caller&latency={latency_ms}\"")
            };
            // Only the video pad of the demuxer is linked: the camera's embedded audio track
            // (`audio = "drop"`) is never parsed or decoded. Audio passthrough arrives with the
            // mixer (castwright/castwright#40).
            Some(format!(
                "{input} ! tsdemux name=demux demux. ! queue max-size-time=500000000 ! {parse} ! {dec} ! {}",
                tail_for(tail, caps)
            ))
        }
        // The decoder is plugged in when the camera's stream shows up (`rtsp`).
        SourceKind::Rtsp {
            uri,
            transport,
            latency_ms,
            ..
        } => Some(rtsp::pipeline(
            uri,
            *transport,
            *latency_ms,
            &tail_for(
                if rtsp::decodes_to_va(caps) {
                    FROM_VA
                } else {
                    SYSTEM
                },
                caps,
            ),
        )),
        SourceKind::Media { path, .. } if is_audio_file(path) => Some(format!(
            "uridecodebin3 uri={} ! {}",
            quoted(&file_uri(path)),
            audio_tail(source, false, hosted)
        )),
        SourceKind::Media { path, .. } => Some(format!(
            "uridecodebin3 uri={} ! queue ! {}",
            quoted(&file_uri(path)),
            // decodebin3 picks VA decoders when they exist; vapostproc also takes system memory.
            tail_for(
                Tail {
                    alpha: false,
                    sync: true,
                    from_va: caps.va
                },
                caps
            )
        )),
        SourceKind::Image { path } => Some(format!(
            "filesrc location={} ! decodebin3 ! videoconvert ! imagefreeze is-live=true ! video/x-raw,framerate=30/1 ! {}",
            quoted(&path.to_string_lossy()),
            tail(SYSTEM_ALPHA)
        )),
        SourceKind::PipewireAudio { node } => Some(format!(
            "{} ! audio/x-raw ! {}",
            pipewire_audio_src(node),
            audio_tail(source, true, hosted)
        )),
        SourceKind::AppAudio { .. } => Some(format!(
            "{} ! {}",
            app_audio_src(elements::Os::CURRENT, source.id.as_str())?,
            audio_tail(source, true, hosted)
        )),
        SourceKind::Camera {
            device_index,
            width,
            height,
            fps,
        } => Some(format!(
            "{} ! queue max-size-buffers=2 leaky=downstream ! {}",
            camera_src(elements::Os::CURRENT, *device_index, *width, *height, *fps)?,
            tail(SYSTEM)
        )),
        SourceKind::Screen {
            display,
            fps,
            cursor,
        } => Some(format!(
            "{} ! queue max-size-buffers=2 leaky=downstream ! {}",
            screen_src(elements::Os::CURRENT, *display, *fps, *cursor)?,
            tail(SYSTEM)
        )),
        // Resampled by the device's own measured rate, so two interfaces on their own
        // clocks stay in one mix all night (#363, `drift`).
        SourceKind::AudioInput { device } => Some(format!(
            "{} ! audio/x-raw ! audioconvert ! {DRIFT_CAPS} ! identity name={} silent=true ! {}",
            audio_input_src(elements::Os::CURRENT, device.as_deref())?,
            drift::ELEMENT,
            audio_tail(source, true, hosted)
        )),
        SourceKind::Color { color } => Some(format!(
            "videotestsrc is-live=true pattern=solid-color foreground-color={} ! video/x-raw,format=BGRA,width=64,height=64,framerate=30/1 ! {}",
            parse_color(color)?,
            tail(SYSTEM_ALPHA)
        )),
        _ => None,
    }
}

/// Everything building a source unit needs beyond the source itself. One per engine.
#[cfg(feature = "gst")]
#[derive(Clone)]
pub struct Context {
    pub caps: MediaCaps,
    /// Keeps window-capture restore tokens across runs.
    pub tokens: std::sync::Arc<dyn window_capture::TokenStore>,
    /// The browser helper browser sources share: the one that paints on the CPU.
    pub browser: std::sync::Arc<browser::BrowserHost>,
    /// The browser helper that paints on the GPU, for `paint = "gpu"` sources, where GPU
    /// paint is available (castwright/castwright#431). Started by the first source that uses
    /// it.
    pub browser_gpu: Option<std::sync::Arc<browser::BrowserHost>>,
    /// Where each source's latest frame lives — the compositor reads from here.
    pub frames: std::sync::Arc<frames::FrameRegistry>,
    /// The program for encoders, per size, from the wgpu compositor.
    pub program: std::sync::Arc<frames::ProgramFeeds>,
    /// Hand each source frame to this instead of the mailbox (a source host).
    pub on_frame: Option<frames::FrameHook>,
    /// The data channel, for data-bound text and images.
    pub data: Option<std::sync::Arc<castwright_core::data::DataStore>>,
    /// Running plugins' `base_url`s, for browser sources at `plugin://` URLs (#239).
    pub plugin_urls: Option<std::sync::Arc<dyn castwright_core::plugin_url::BaseUrls>>,
    /// Looks up `keyring:…`/`env:…` references: RTSP cameras' logins (#540).
    pub secrets: Option<rtsp::Secrets>,
}

#[cfg(feature = "gst")]
impl Context {
    /// Detected capabilities, in-memory tokens, and the helper next to the running binary.
    pub fn detect() -> Self {
        Self {
            caps: MediaCaps::detect(),
            tokens: std::sync::Arc::new(window_capture::MemoryTokenStore::default()),
            browser: std::sync::Arc::new(browser::BrowserHost::new(
                browser::BrowserHost::default_program(),
            )),
            browser_gpu: None,
            frames: Default::default(),
            program: Default::default(),
            on_frame: None,
            data: None,
            plugin_urls: None,
            secrets: None,
        }
    }
}

/// A supervised unit for a source, or `None` if this build can't run that kind yet. Uses a
/// fresh [`Context`]; the engine keeps one and calls [`source_unit_in`].
#[cfg(feature = "gst")]
pub fn source_unit(
    source: &Source,
    caps: MediaCaps,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    source_unit_in(
        source,
        &Context {
            caps,
            ..Context::detect()
        },
    )
}

#[cfg(feature = "gst")]
fn data_unit(
    source: &Source,
    ctx: &Context,
    drawing: text::Drawing,
    width: u32,
    height: u32,
) -> Box<dyn castwright_core::unit::Unit> {
    let unit = text::DataUnit::new(source.id.as_str(), drawing, width, height, ctx.data.clone());
    ctx.frames.insert(
        source.id.as_str(),
        frames::FrameSource::Mailbox(unit.mailbox()),
    );
    Box::new(unit)
}

/// A supervised unit for a source, built with the engine's shared [`Context`].
#[cfg(feature = "gst")]
pub fn source_unit_in(
    source: &Source,
    ctx: &Context,
) -> Option<Box<dyn castwright_core::unit::Unit>> {
    let caps = ctx.caps;
    match &source.kind {
        SourceKind::WindowCapture { .. } => {
            let unit = window_capture::WindowCaptureUnit::new(
                source.id.as_str(),
                ctx.tokens.clone(),
                caps,
            )
            .on_frame(ctx.on_frame.clone());
            ctx.frames.insert(
                source.id.as_str(),
                frames::FrameSource::Mailbox(unit.mailbox()),
            );
            return Some(Box::new(unit));
        }
        SourceKind::Text {
            text,
            width,
            height,
            size,
            color,
            font,
            background,
            align,
        } => {
            let style = text::TextStyle {
                template: text.clone(),
                size: *size,
                color: castwright_core::model::parse_color(color)?,
                font: font.clone(),
                background: match background {
                    Some(b) => Some(castwright_core::model::parse_color(b)?),
                    None => None,
                },
                align: *align,
            };
            return Some(data_unit(
                source,
                ctx,
                text::Drawing::Text(style),
                *width,
                *height,
            ));
        }
        // Decoded once in the engine and redrawn only when the file changes (#403).
        SourceKind::Image { path } => {
            let unit = still::StillUnit::new(source.id.as_str(), path);
            ctx.frames.insert(
                source.id.as_str(),
                frames::FrameSource::Mailbox(unit.mailbox()),
            );
            return Some(Box::new(unit));
        }
        SourceKind::DataImage { key, width, height } => {
            let drawing = text::Drawing::Image { key: key.clone() };
            return Some(data_unit(source, ctx, drawing, *width, *height));
        }
        SourceKind::Browser {
            url,
            width,
            height,
            fps,
            paint,
            // Acted on by the engine's program follower, not the unit.
            reload_when_active: _,
        } => {
            let unit = browser::BrowserUnit::new(
                source.id.as_str(),
                url,
                *width,
                *height,
                *fps,
                ctx.browser.clone(),
            )
            .with_plugin_urls(ctx.plugin_urls.clone());
            // `paint = "gpu"`: on the GPU helper (castwright/castwright#431). Everything else,
            // and a GPU source where there's no GPU helper, takes the shared-memory path.
            #[cfg(unix)]
            if paint.is_gpu() {
                match &ctx.browser_gpu {
                    Some(gpu_host) => {
                        let feed = std::sync::Arc::new(browser_gpu::GpuFeed::new(
                            source.id.as_str(),
                            ctx.frames.copier(),
                        ));
                        let unit = unit.on_gpu(gpu_host.clone(), feed.clone());
                        ctx.frames.insert(
                            source.id.as_str(),
                            frames::FrameSource::BrowserGpu {
                                shm: unit.frame_path().into(),
                                feed,
                            },
                        );
                        return Some(Box::new(unit));
                    }
                    None => eprintln!(
                        "castwright-media: browser source {} asks for GPU paint, but {}; painting on the CPU",
                        source.id.as_str(),
                        browser::gpu_unavailable().unwrap_or("there's no GPU browser helper")
                    ),
                }
            }
            #[cfg(not(unix))]
            let _ = paint;
            ctx.frames.insert(
                source.id.as_str(),
                frames::FrameSource::Shm(unit.frame_path().into()),
            );
            return Some(Box::new(unit));
        }
        _ => {}
    }
    let desc = source_pipeline_in(source, caps, ctx.on_frame.is_some())?;
    let stall = match &source.kind {
        SourceKind::Srt {
            stall_timeout_s, ..
        }
        | SourceKind::Rtsp {
            stall_timeout_s, ..
        } => std::time::Duration::from_secs(u64::from(*stall_timeout_s)),
        _ => std::time::Duration::from_secs(u64::from(
            castwright_core::model::DEFAULT_STALL_TIMEOUT_S,
        )),
    };
    if let SourceKind::Rtsp {
        uri,
        codec,
        credentials_ref,
        ..
    } = &source.kind
    {
        let unit = rtsp::RtspUnit::new(
            desc,
            stall,
            uri,
            *codec,
            caps,
            credentials_ref.clone(),
            ctx.secrets.clone(),
        )
        .on_frame(ctx.on_frame.clone());
        ctx.frames.insert(
            source.id.as_str(),
            frames::FrameSource::Mailbox(unit.mailbox()),
        );
        return Some(Box::new(unit));
    }
    let looping = matches!(source.kind, SourceKind::Media { looping: true, .. });
    let mut unit = pipeline::PipelineUnit::new(desc, stall)
        .looping(looping)
        .on_frame(ctx.on_frame.clone());
    if matches!(source.kind, SourceKind::AudioInput { .. }) {
        unit = unit.with_setup(Box::new(drift::install));
    }
    if matches!(source.kind, SourceKind::AppAudio { .. }) {
        unit = unit.with_setup(Box::new(app_audio_setup));
    }
    // An SRT caller says why it's offline: unreachable, not streaming, or no video.
    if let SourceKind::Srt { uri, .. } = &source.kind
        && let Some((host, port)) = srt::host_port(uri)
    {
        let unit = srt::SrtUnit::new(unit, host, port);
        ctx.frames.insert(
            source.id.as_str(),
            frames::FrameSource::Mailbox(unit.mailbox()),
        );
        return Some(Box::new(unit));
    }
    if source.kind.has_video() {
        ctx.frames.insert(
            source.id.as_str(),
            frames::FrameSource::Mailbox(unit.mailbox()),
        );
    }
    Some(Box::new(unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "gst", unix))]
    fn browser_source(id: &str, paint: Option<&str>) -> Source {
        let mut v = serde_json::json!({
            "id": id, "name": id, "kind": "browser", "url": "about:blank", "width": 64, "height": 32,
        });
        if let Some(p) = paint {
            v["paint"] = p.into();
        }
        serde_json::from_value(v).unwrap()
    }

    /// Which way a source's frames come: `true` for the GPU helper's path.
    #[cfg(all(feature = "gst", unix))]
    fn routed_to_gpu(ctx: &Context, source: &Source) -> bool {
        // Built, never started: no helper runs.
        let _unit = source_unit_in(source, ctx).unwrap();
        match ctx.frames.get(source.id.as_str()).unwrap() {
            frames::FrameSource::BrowserGpu { .. } => true,
            frames::FrameSource::Shm(_) => false,
            frames::FrameSource::Mailbox(_) => panic!("a browser source in a mailbox"),
        }
    }

    #[cfg(all(feature = "gst", unix))]
    #[test]
    fn a_browser_source_goes_to_the_gpu_helper_only_when_it_asks_and_there_is_one() {
        let gpu = std::sync::Arc::new(
            browser::BrowserHost::new("/nonexistent/castwright-browser").with_gpu(true),
        );
        let ctx = Context {
            browser_gpu: Some(gpu.clone()),
            ..Context::detect()
        };
        assert!(!routed_to_gpu(&ctx, &browser_source("overlay", None)));
        assert!(!routed_to_gpu(&ctx, &browser_source("chat", Some("cpu"))));
        assert!(routed_to_gpu(&ctx, &browser_source("intro", Some("gpu"))));
        // Building units starts nothing.
        assert!(!gpu.started() && !ctx.browser.started());
        // No GPU helper here (no display, not Linux, or turned off): on the CPU after all.
        let ctx = Context {
            browser_gpu: None,
            ..Context::detect()
        };
        assert!(!routed_to_gpu(&ctx, &browser_source("intro2", Some("gpu"))));
    }

    #[cfg(feature = "gst")]
    #[test]
    fn an_encoder_is_tried_before_it_counts() {
        gstreamer::init().unwrap();
        let t = std::time::Duration::from_secs(10);
        assert!(!encodes("nonexistentelement", t));
        if gstreamer::ElementFactory::find("x264enc").is_some() {
            assert!(encodes("x264enc", t));
        }
    }
    use castwright_core::model::{AudioPolicy, Id};

    fn src(kind: SourceKind) -> Source {
        Source {
            fallback: None,
            id: Id::new("s"),
            name: "S".into(),
            kind,
            audio: AudioPolicy::Use,
            volume: 1.0,
            mute: false,
            offset_ms: 0,
            video_delay_ms: 0,
            profiles: Vec::new(),
            extra: Default::default(),
        }
    }

    const VA: MediaCaps = MediaCaps {
        va: true,
        va_jpeg: false,
        va_decode: false,
        dmabuf: false,
        videotoolbox: false,
    };
    const VA_JPEG: MediaCaps = MediaCaps {
        va_jpeg: true,
        ..VA
    };
    const SW: MediaCaps = MediaCaps {
        va: false,
        va_jpeg: false,
        va_decode: false,
        dmabuf: false,
        videotoolbox: false,
    };

    #[test]
    fn mac_cameras_screens_and_mics_use_avfoundation_and_coreaudio() {
        use elements::Os;
        assert_eq!(
            camera_src(Os::MacOs, None, Some(1280), Some(720), Some(30)).unwrap(),
            "avfvideosrc device-index=0 do-timestamp=true ! video/x-raw,width=1280,height=720,framerate=30/1"
        );
        assert_eq!(
            camera_src(Os::Windows, Some(2), None, None, None).unwrap(),
            "mfvideosrc device-index=2 do-timestamp=true ! video/x-raw"
        );
        assert_eq!(camera_src(Os::Linux, None, None, None, None), None);
        let s = screen_src(Os::MacOs, Some(1), 60, false).unwrap();
        assert!(
            s.starts_with(
                "avfvideosrc capture-screen=true capture-screen-cursor=false device-index=1"
            ) && s.ends_with("video/x-raw,framerate=60/1"),
            "{s}"
        );
        assert_eq!(screen_src(Os::Linux, None, 30, true), None);
        assert_eq!(
            audio_input_src(Os::MacOs, Some("AppleUSBAudioEngine:RODE:1")).unwrap(),
            r#"osxaudiosrc unique-id="AppleUSBAudioEngine:RODE:1" do-timestamp=true"#
        );
        assert_eq!(
            audio_input_src(Os::MacOs, None).unwrap(),
            "osxaudiosrc do-timestamp=true"
        );
        assert_eq!(audio_input_src(Os::Windows, None), None);
    }

    #[test]
    fn va_sources_hand_over_linear_nv12_dmabufs_for_the_wgpu_compositor() {
        let gpu = MediaCaps {
            dmabuf: true,
            ..VA_JPEG
        };
        let pixy = src(SourceKind::V4l2 {
            device: "/dev/video0".into(),
            format: Some(V4l2Format::Mjpeg),
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
            controls: Default::default(),
        });
        let d = source_pipeline(&pixy, gpu).unwrap();
        assert!(
            d.contains("vajpegdec")
                && d.contains("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12"),
            "{d}"
        );
        // Without VA there is nothing to hand over; with GL the frames come down as before.
        let d = source_pipeline(&pixy, MediaCaps { dmabuf: true, ..SW }).unwrap();
        assert!(!d.contains("DMABuf"), "{d}");
        assert!(!source_pipeline(&pixy, VA_JPEG).unwrap().contains("DMABuf"));
        // VA without the JPEG opt-in: libjpeg, frames in system memory.
        let d = source_pipeline(&pixy, MediaCaps { dmabuf: true, ..VA }).unwrap();
        assert!(!d.contains("vajpegdec") && !d.contains("DMABuf"), "{d}");
    }

    #[test]
    fn test_pattern_pipeline_has_a_tap() {
        let d = source_pipeline(
            &src(SourceKind::TestPattern {
                pattern: "smpte".into(),
                width: 640,
                height: 360,
                fps: 30,
            }),
            VA,
        )
        .unwrap();
        assert!(
            d.contains("pattern=smpte")
                && d.contains("framerate=30/1")
                && d.contains("name=cw-tap"),
            "{d}"
        );
    }

    #[test]
    fn mjpeg_camera_decodes_in_software_unless_va_jpeg_is_opted_into() {
        let pixy = src(SourceKind::V4l2 {
            device: "/dev/video0".into(),
            format: Some(V4l2Format::Mjpeg),
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
            controls: Default::default(),
        });
        let va = source_pipeline(&pixy, VA_JPEG).unwrap();
        assert!(va.starts_with("v4l2src device=/dev/video0"), "{va}");
        assert!(
            va.contains("image/jpeg,width=1280,height=720,framerate=30/1 ! jpegparse ! vajpegdec"),
            "{va}"
        );
        assert!(
            va.contains("vapostproc ! video/x-raw,format=NV12") && va.contains("cw-tap"),
            "{va}"
        );
        // VA present but not opted into, as on the G11 by default (castwright/castwright#186),
        // and no VA at all: both libjpeg.
        for caps in [VA, SW] {
            let sw = source_pipeline(&pixy, caps).unwrap();
            assert!(
                sw.contains("jpegparse ! jpegdec")
                    && !sw.contains("vajpegdec")
                    && !sw.contains("vapostproc"),
                "{sw}"
            );
        }
    }

    #[test]
    fn va_switches_are_opt_in() {
        for on in ["1", "true", "YES", " on "] {
            assert!(opted_in(Some(on)), "{on}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!opted_in(off), "{off:?}");
        }
    }

    #[test]
    fn compositor_va_follows_the_encoders_and_can_be_switched_off() {
        // Software encoders: never VA output frames, whatever the switch says (#294).
        for switch in [None, Some("on"), Some("1"), Some("off")] {
            assert!(!compositor_va_with(SW, switch), "{switch:?}");
        }
        // VA encoders: on unless switched off (#186).
        for switch in [None, Some(""), Some("1"), Some("on"), Some("auto")] {
            assert!(compositor_va_with(VA, switch), "{switch:?}");
        }
        for off in ["off", "OFF", " 0 ", "false", "no"] {
            assert!(!compositor_va_with(VA, Some(off)), "{off}");
        }
        // The jpeg and dmabuf opt-ins don't move it.
        let va_all = MediaCaps {
            va_jpeg: true,
            dmabuf: true,
            ..VA
        };
        assert!(compositor_va_with(va_all, None));
    }

    #[test]
    fn sources_can_be_switched_off_va() {
        let va_all = MediaCaps {
            va_jpeg: true,
            dmabuf: true,
            ..VA
        };
        for switch in [None, Some(""), Some("1"), Some("on")] {
            assert_eq!(source_caps_with(va_all, switch), va_all, "{switch:?}");
        }
        for off in ["off", "OFF", " 0 ", "false", "no"] {
            assert_eq!(source_caps_with(va_all, Some(off)), SW, "{off}");
        }
        assert_eq!(source_caps_with(SW, None), SW);
    }

    #[cfg(feature = "gst")]
    #[test]
    fn the_compositor_and_the_encoders_agree_on_va() {
        for caps in [VA, SW] {
            assert_eq!(
                compositor_va_with(caps, None),
                output::encoder_element(castwright_core::model::Codec::H264, caps) == "vah264enc"
            );
        }
    }

    #[test]
    fn raw_loopback_feed_converts_without_forcing_a_size() {
        let hud = src(SourceKind::V4l2 {
            device: "/dev/video10".into(),
            format: None,
            width: None,
            height: None,
            fps: None,
            controls: Default::default(),
        });
        let d = source_pipeline(&hud, VA).unwrap();
        assert!(
            d.starts_with("v4l2src device=/dev/video10 do-timestamp=true ! video/x-raw ! queue")
                && d.contains("videoconvert chroma-mode=none ! video/x-raw,format=NV12")
                && !d.contains("vapostproc"),
            "raw feeds convert on the CPU (VA's BGRx conversion tints green): {d}"
        );
        assert!(
            d.contains("leaky=downstream"),
            "a slow consumer drops frames instead of blocking the camera: {d}"
        );
    }

    #[test]
    fn srt_camera_decodes_only_video_with_its_codec() {
        let mevo = src(SourceKind::Srt {
            uri: "srt://192.0.2.33:4201".into(),
            codec: Codec::Hevc,
            latency_ms: 300,
            stall_timeout_s: 3,
            camera: None,
            controls: Default::default(),
        });
        let d = source_pipeline(&mevo, VA).unwrap();
        assert!(
            d.starts_with(
                r#"srtsrc name=cw-srt uri="srt://192.0.2.33:4201?mode=caller&latency=300""#
            ),
            "{d}"
        );
        assert!(
            d.contains("h265parse ! vah265dec") && !d.contains("aac"),
            "{d}"
        );
        let sw = source_pipeline(&mevo, SW).unwrap();
        assert!(sw.contains("avdec_h265"), "{sw}");
        // VA decode to system memory, as OBS does it: no vapostproc anywhere (#404), even
        // with the rest of the sources switched off VA.
        let obs_way = MediaCaps {
            va_decode: true,
            ..VA
        };
        for caps in [obs_way, source_caps_with(obs_way, Some("off"))] {
            let d = source_pipeline(&mevo, caps).unwrap();
            assert!(
                d.contains(
                    "h265parse ! vah265dec ! video/x-raw ! videoconvert ! video/x-raw,format=NV12"
                ) && !d.contains("vapostproc")
                    && !d.contains("DMABuf"),
                "{d}"
            );
        }
        let h264 = src(SourceKind::Srt {
            uri: "srt://h:1?streamid=x".into(),
            codec: Codec::H264,
            latency_ms: 120,
            stall_timeout_s: 3,
            camera: None,
            controls: Default::default(),
        });
        let d = source_pipeline(&h264, VA).unwrap();
        assert!(
            d.contains(r#"uri="srt://h:1?streamid=x&mode=caller&latency=120""#)
                && d.contains("vah264dec"),
            "{d}"
        );
        let relay = src(SourceKind::Srt {
            uri: "udp://127.0.0.1:4202".into(),
            codec: Codec::Hevc,
            latency_ms: 300,
            stall_timeout_s: 3,
            camera: None,
            controls: Default::default(),
        });
        let d = source_pipeline(&relay, VA).unwrap();
        assert!(
            d.starts_with(r#"udpsrc uri="udp://127.0.0.1:4202" buffer-size=4194304 ! queue"#)
                && d.contains("leaky=downstream ! tsdemux"),
            "a udp relay is read as MPEG-TS without SRT options: {d}"
        );
    }

    #[test]
    fn audio_files_tap_audio_and_play_in_real_time() {
        let music = src(SourceKind::Media {
            path: "/srv/music/chill song.wav".into(),
            looping: true,
        });
        let d = source_pipeline(&music, VA).unwrap();
        assert!(
            d.starts_with(
                r#"uridecodebin3 uri="file:///srv/music/chill%20song.wav" ! audioconvert"#
            ),
            "{d}"
        );
        assert!(
            d.contains("cw-tap") && d.ends_with("interaudiosink sync=true channel=cw-audio-s"),
            "a file is paced by the clock: {d}"
        );
        assert!(
            d.contains("cw-tap") && d.contains("rate=48000,channels=2") && !d.contains("video"),
            "{d}"
        );
    }

    #[test]
    fn video_files_sync_to_the_clock() {
        let intro = src(SourceKind::Media {
            path: "/srv/intro.mp4".into(),
            looping: false,
        });
        let d = source_pipeline(&intro, VA).unwrap();
        assert!(
            d.contains(r#"uri="file:///srv/intro.mp4""#) && d.contains("format=NV12"),
            "{d}"
        );
        assert!(
            d.ends_with("sync=true") && d.contains("appsink name=cw-out"),
            "a file must play at its own rate, not as fast as it decodes: {d}"
        );
    }

    #[test]
    fn images_keep_alpha_and_freeze_into_a_live_stream() {
        let logo = src(SourceKind::Image {
            path: "/srv/logos/logo.png".into(),
        });
        let d = source_pipeline(&logo, VA).unwrap();
        assert!(
            d.starts_with(r#"filesrc location="/srv/logos/logo.png" ! decodebin3"#),
            "{d}"
        );
        assert!(
            d.contains("imagefreeze is-live=true")
                && d.contains("videoconvert ! video/x-raw,format=BGRA"),
            "{d}"
        );
        let sw = source_pipeline(&logo, SW).unwrap();
        assert!(
            sw.contains("video/x-raw,format=BGRA") && !sw.contains("vapostproc"),
            "{sw}"
        );
    }

    #[test]
    fn colours_become_solid_test_patterns() {
        let bg = src(SourceKind::Color {
            color: "#10203080".into(),
        });
        let d = source_pipeline(&bg, SW).unwrap();
        assert!(
            d.contains(&format!("foreground-color={}", 0x8010_2030u32))
                && d.contains("format=BGRA"),
            "{d}"
        );
        assert!(
            source_pipeline(
                &src(SourceKind::Color {
                    color: "nope".into()
                }),
                SW
            )
            .is_none()
        );
    }

    #[test]
    fn pipewire_audio_targets_the_node_by_name_and_fails_on_disconnect() {
        let mic = src(SourceKind::PipewireAudio {
            node: "alsa_input.usb-DJI_Mic".into(),
        });
        let d = source_pipeline(&mic, VA).unwrap();
        assert!(
            d.starts_with(r#"pipewiresrc target-object="alsa_input.usb-DJI_Mic""#),
            "{d}"
        );
        assert!(
            d.contains("on-disconnect=error") && d.contains("audioconvert") && d.contains("cw-tap"),
            "{d}"
        );
        assert!(
            d.contains("interaudiosink sync=false"),
            "a mic is paced by its device: {d}"
        );
    }

    #[test]
    fn every_audio_capture_asks_for_a_pool_with_slack() {
        // Two buffers lost whole cycles on some starts (#628).
        let nodes = [
            "alsa_input.usb-DJI_Mic",
            "alsa_output.pci-0000_05_00.1.hdmi-stereo-extra1.monitor",
        ];
        for node in nodes
            .into_iter()
            .chain(DEFAULT_MONITOR_NAMES.iter().copied())
        {
            let s = src(SourceKind::PipewireAudio { node: node.into() });
            let d = source_pipeline(&s, VA).unwrap();
            assert!(
                d.contains("pipewiresrc ") && d.contains(" min-buffers=8 "),
                "{d}"
            );
        }
    }

    #[test]
    fn a_monitor_name_captures_the_sink_it_belongs_to() {
        let out = src(SourceKind::PipewireAudio {
            node: "alsa_output.pci-0000_05_00.1.hdmi-stereo-extra1.monitor".into(),
        });
        let d = source_pipeline(&out, VA).unwrap();
        assert!(
            d.starts_with(
                r#"pipewiresrc target-object="alsa_output.pci-0000_05_00.1.hdmi-stereo-extra1""#
            ),
            "{d}"
        );
        assert!(
            d.contains("stream.capture.sink=true")
                && d.contains("node.dont-fallback=true")
                && d.contains("on-disconnect=error"),
            "{d}"
        );
    }

    #[test]
    fn the_default_monitor_follows_the_default_output() {
        for name in DEFAULT_MONITOR_NAMES {
            let out = src(SourceKind::PipewireAudio { node: name.into() });
            let d = source_pipeline(&out, VA).unwrap();
            assert!(!d.contains("target-object"), "{d}");
            assert!(d.contains("stream.capture.sink=true"), "{d}");
            assert!(
                !d.contains("dont-fallback") && !d.contains("dont-reconnect"),
                "{d}"
            );
        }
    }

    #[test]
    fn an_app_strip_captures_through_its_own_unconnected_stream() {
        let mut s = src(SourceKind::AppAudio {
            app: "spotify".into(),
        });
        s.id = Id::new("music");
        let d = source_pipeline(&s, VA);
        if elements::Os::CURRENT != elements::Os::Linux {
            assert_eq!(d, None, "Linux only until Phase 3");
            return;
        }
        let d = d.unwrap();
        assert!(
            d.contains("pipewiresrc autoconnect=false client-name=castwright-app.music ")
                && d.contains("node.name=castwright-app.music")
                && d.contains("node.autoconnect=false")
                && d.contains("min-buffers=8"),
            "{d}"
        );
        assert!(
            !d.contains("target-object") && !d.contains("on-disconnect=error"),
            "it targets nothing and a stream leaving is no error: {d}"
        );
        assert!(
            d.contains("wave=silence") && d.contains("ignore-inactive-pads=true"),
            "{d}"
        );
        assert!(
            d.ends_with(&format!(
                "identity name=cw-tap silent=true ! interaudiosink sync=false channel={}",
                audio_channel("music")
            )),
            "{d}"
        );
    }

    #[test]
    fn app_audio_is_linux_only_for_now() {
        assert!(app_audio_src(elements::Os::Linux, "m").is_some());
        assert_eq!(app_audio_src(elements::Os::MacOs, "m"), None);
        assert_eq!(app_audio_src(elements::Os::Windows, "m"), None);
    }

    /// An app strip's mix with `capture` where PipeWire's goes, run as a unit on the system
    /// clock, its loudest sample each 100 ms window read at `cw-tap`.
    #[cfg(feature = "gst")]
    fn app_mix_unit(
        capture: &str,
    ) -> (
        pipeline::PipelineUnit,
        std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
    ) {
        use castwright_core::unit::Unit;
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let desc = format!(
            "{} ! identity name=cw-tap silent=true ! fakesink sync=false async=false",
            app_audio_mix(capture)
        );
        let mut u = pipeline::PipelineUnit::new(desc, std::time::Duration::from_secs(1))
            .with_setup(Box::new(app_audio_setup));
        u.start().unwrap();
        let peaks = std::sync::Arc::new(std::sync::Mutex::new(vec![0.0f32]));
        let (p, t0) = (peaks.clone(), std::time::Instant::now());
        u.element("cw-tap")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(b) = info.buffer()
                    && let Ok(m) = b.map_readable()
                {
                    let peak = m
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c).abs())
                        .fold(0.0, f32::max);
                    let mut p = p.lock().unwrap();
                    let window = (t0.elapsed().as_millis() / 100) as usize;
                    let n = p.len().max(window + 1);
                    p.resize(n, 0.0);
                    p[window] = p[window].max(peak);
                }
                gst::PadProbeReturn::Ok
            });
        (u, peaks)
    }

    #[cfg(feature = "gst")]
    fn live_for(u: &mut pipeline::PipelineUnit, secs: f32) {
        use castwright_core::unit::{Unit, UnitHealth};
        let t0 = std::time::Instant::now();
        while t0.elapsed().as_secs_f32() < secs {
            let h = u.health();
            assert!(
                matches!(h, UnitHealth::Live { .. } | UnitHealth::Starting),
                "{h:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(matches!(u.health(), UnitHealth::Live { fps: Some(_) }));
    }

    /// Nothing linked yet: an app that isn't running. The strip runs, silent.
    #[cfg(feature = "gst")]
    #[test]
    fn an_app_strip_with_nothing_playing_runs_silent() {
        gstreamer::init().unwrap();
        let (mut u, peaks) =
            app_mix_unit(&format!("appsrc is-live=true format=time caps={MIX_CAPS}"));
        live_for(&mut u, 2.0);
        let p = peaks.lock().unwrap().clone();
        assert!(p.len() >= 15, "it keeps flowing: {p:?}");
        assert!(p.iter().all(|v| *v == 0.0), "{p:?}");
    }

    /// The app plays, then its stream goes (it quit, or paused): playing, then silent, and
    /// live all the way through, with no restart.
    #[cfg(feature = "gst")]
    #[test]
    fn an_app_strip_goes_from_playing_to_silent_and_stays_live() {
        use castwright_core::unit::Unit;
        gstreamer::init().unwrap();
        // One second of tone (100 buffers of 10 ms), then the stream ends.
        let (mut u, peaks) = app_mix_unit(&format!(
            "audiotestsrc is-live=true wave=sine volume=0.5 samplesperbuffer=480 num-buffers=100 \
             ! {MIX_CAPS}"
        ));
        live_for(&mut u, 2.5);
        let p = peaks.lock().unwrap().clone();
        u.stop();
        assert!(p.len() >= 20, "{p:?}");
        assert!(
            p[2..7].iter().all(|v| *v > 0.3),
            "playing: the tone is heard: {p:?}"
        );
        let tail = &p[15..p.len() - 1];
        assert!(
            !tail.is_empty() && tail.iter().all(|v| *v == 0.0),
            "gone: silent: {p:?}"
        );
    }

    #[test]
    fn audio_targets() {
        assert_eq!(
            audio_target("alsa_input.usb-Mic"),
            AudioTarget::Input("alsa_input.usb-Mic")
        );
        assert_eq!(
            audio_target("speakers.monitor"),
            AudioTarget::Output("speakers")
        );
        assert_eq!(audio_target(".monitor"), AudioTarget::Input(".monitor"));
        assert_eq!(
            audio_target("@DEFAULT_MONITOR@"),
            AudioTarget::DefaultOutput
        );
        assert_eq!(
            audio_target("@DEFAULT_SINK@.monitor"),
            AudioTarget::DefaultOutput
        );
    }

    #[test]
    fn file_uris_escape_odd_characters() {
        assert_eq!(
            file_uri(Path::new("/a b/c#d.png")),
            "file:///a%20b/c%23d.png"
        );
    }

    #[test]
    fn unsupported_kinds_return_none() {
        assert!(
            source_pipeline(&src(SourceKind::WindowCapture { title_hint: None }), VA).is_none()
        );
    }
}

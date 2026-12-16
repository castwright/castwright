// SPDX-License-Identifier: AGPL-3.0-or-later
//! An RTSP camera source (castwright/castwright#540): the wired IP cameras — security-style
//! domes and bullets — that offer nothing but RTSP, with H.264 or H.265 over RTP.
//!
//! `rtspsrc` asks the camera for video only (its audio track is never set up), and the
//! depayloader, parser and decoder are picked when the camera's stream shows up, from what its
//! stream description says it sends. Decoding follows the SRT camera's policy: VA straight to
//! system memory when opted in, VA with a download, or libav. MJPEG is refused: VA JPEG hung
//! the G11 (castwright/castwright#186), and a camera that does MJPEG does H.264 too.
//!
//! The login never goes in the uri or the pipeline description, both of which can end up in a
//! log: it's resolved from `credentials_ref` at each start and set on `rtspsrc`'s `user-id` and
//! `user-pw`, and every reason the unit gives is scrubbed of it.
//!
//! Why it's offline, in the SRT camera's words where they apply: "connected, but no video"
//! (castwright/castwright#509) once the camera's stream is up but sends nothing, or what went
//! wrong reaching it: no answer, a login turned down, no stream at that path.

use std::sync::Arc;
#[cfg(feature = "gst")]
use std::sync::Mutex;
#[cfg(feature = "gst")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "gst")]
use std::time::{Duration, Instant};

#[cfg(feature = "gst")]
use castwright_core::model::split_login;
use castwright_core::model::{RtspCodec, RtspTransport};
#[cfg(feature = "gst")]
use castwright_core::unit::{Unit, UnitHealth};
#[cfg(feature = "gst")]
use gstreamer as gst;
#[cfg(feature = "gst")]
use gstreamer::prelude::*;

use crate::MediaCaps;
#[cfg(feature = "gst")]
use crate::frames::Mailbox;
#[cfg(feature = "gst")]
use crate::pipeline::{PipelineUnit, Setup};

/// The `rtspsrc` element's name in a source pipeline.
pub const RTSP_ELEMENT: &str = "cw-rtsp";
/// Where the decoder picked for the camera's stream feeds the rest of the pipeline.
pub const VIDEO_IN: &str = "cw-rtsp-video";

/// How long a connected camera may go without video before it's called offline.
#[cfg(feature = "gst")]
const CONNECTED_GRACE: Duration = Duration::from_secs(5);

/// Resolves a `keyring:…` or `env:…` reference to what it holds (the engine's secrets).
pub type Secrets = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// The host and port of an RTSP uri: `rtsp://192.0.2.64/…` → (`192.0.2.64`, 554).
pub fn host_port(uri: &str) -> Option<(String, u16)> {
    let (rest, default) = match uri.strip_prefix("rtsp://") {
        Some(r) => (r, 554),
        None => (uri.strip_prefix("rtsps://")?, 322),
    };
    let authority = rest.split(['/', '?']).next()?;
    // Never takes a login (config refuses one), but never shows it either.
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default,
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, default),
        }
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// The pipeline description for an RTSP camera. Its decoder comes later ([`decoder`]): this
/// holds the source and everything after the decoder, and no login.
pub fn pipeline(uri: &str, transport: RtspTransport, latency_ms: u32, tail: &str) -> String {
    let protocols = match transport {
        RtspTransport::Tcp => "tcp",
        RtspTransport::Udp => "udp",
    };
    // `tcp-timeout`: a camera that's off fails in 5 s rather than rtspsrc's 20, so the
    // supervisor's retries come round sooner. `drop-on-latency`: the jitter buffer never holds
    // more than `latency_ms`, so a burst never leaves the picture running late.
    format!(
        "rtspsrc name={RTSP_ELEMENT} location=\"{uri}\" protocols={protocols} latency={latency_ms} \
         drop-on-latency=true tcp-timeout=5000000 \
         queue name={VIDEO_IN} max-size-time=500000000 ! {tail}"
    )
}

/// Whether the decoder hands over VA surfaces for the tail to download.
pub fn decodes_to_va(caps: MediaCaps) -> bool {
    !caps.va_decode && caps.va
}

/// Depayloader, parser and decoder for what the camera sends (`encoding-name` from its RTP
/// caps), or why it won't be shown.
pub fn decoder(encoding: &str, want: RtspCodec, caps: MediaCaps) -> Result<String, String> {
    let sends = match encoding.to_ascii_uppercase().as_str() {
        "H264" => RtspCodec::H264,
        "H265" | "HEVC" => RtspCodec::Hevc,
        "JPEG" | "MJPEG" => {
            return Err(
                "the camera sends MJPEG, which Castwright doesn't take: set its stream to H.264 \
                 or H.265 in the camera's video settings"
                    .into(),
            );
        }
        other => {
            return Err(format!(
                "the camera sends `{other}`; Castwright takes H.264 or H.265"
            ));
        }
    };
    let name = |c| match c {
        RtspCodec::H264 => "H.264",
        _ => "H.265",
    };
    if want != RtspCodec::Auto && want != sends {
        return Err(format!(
            "the camera sends {}, but the source says codec = \"{}\": set codec = \"{}\" or \"auto\"",
            name(sends),
            if want == RtspCodec::H264 {
                "h264"
            } else {
                "hevc"
            },
            if sends == RtspCodec::H264 {
                "h264"
            } else {
                "hevc"
            },
        ));
    }
    let (depay, parse, hw, sw) = match sends {
        RtspCodec::H264 => ("rtph264depay", "h264parse", "vah264dec", "avdec_h264"),
        _ => ("rtph265depay", "h265parse", "vah265dec", "avdec_h265"),
    };
    // The SRT camera's policy: VA to system memory (`va_decode`), VA surfaces downloaded in
    // the tail, else libav on the CPU.
    let dec = if caps.va_decode {
        format!("{hw} ! video/x-raw")
    } else if caps.va {
        hw.to_string()
    } else {
        sw.to_string()
    };
    Ok(format!("{depay} ! {parse} ! {dec}"))
}

/// `reason` with the login taken out, wherever it shows up.
pub fn scrub(reason: &str, login: Option<&(String, String)>) -> String {
    let mut r = reason.to_string();
    if let Some((user, password)) = login {
        // Longest first, so a password holding the user's name goes whole.
        let mut parts = [password.as_str(), user.as_str()];
        parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for p in parts {
            if p.len() >= 3 {
                r = r.replace(p, "***");
            }
        }
    }
    r
}

/// What a failed camera's reason says, from GStreamer's and what's known.
pub fn explain(raw: &str, connected: bool, host: &str, port: u16, has_login: bool) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("unauthorized") || lower.contains("not authorized") || lower.contains("401") {
        return if has_login {
            format!("{host} turned the login down: check the user and password in credentials_ref")
        } else {
            format!("{host} wants a login: set credentials_ref")
        };
    }
    if lower.contains("not found") || lower.contains("404") {
        return format!("{host} has no stream at that path: check the uri's path");
    }
    if !connected
        && (lower.contains("could not open resource")
            || lower.contains("failed to connect")
            || lower.contains("connection refused"))
    {
        return format!("can't connect to {host}:{port}: is the camera on and on the network?");
    }
    if connected
        && (lower.contains("could not read")
            || lower.contains("stream ended")
            || lower.contains("connection closed"))
    {
        return format!("{host} closed the stream");
    }
    raw.to_string()
}

#[cfg(feature = "gst")]
/// A camera's login, resolved at start, for `rtspsrc` and for scrubbing.
type Login = Arc<Mutex<Option<(String, String)>>>;

#[cfg(feature = "gst")]
/// Sets the login on `rtspsrc`, asks the camera for video only, and plugs in the decoder for
/// what it sends when its stream shows up.
fn setup(
    login: Login,
    codec: RtspCodec,
    caps: MediaCaps,
    connected: Arc<AtomicBool>,
    refused: Arc<Mutex<Option<String>>>,
) -> Setup {
    Box::new(move |pipeline| {
        let src = pipeline
            .by_name(RTSP_ELEMENT)
            .ok_or("the pipeline has no rtspsrc")?;
        if let Some((user, password)) = login.lock().unwrap().as_ref() {
            src.set_property("user-id", user);
            src.set_property("user-pw", password);
        }
        // Video only: the camera's audio track is never set up (`audio` is video-only for
        // network cameras, as for SRT).
        src.connect("select-stream", false, |args| {
            let caps = args.get(2).and_then(|v| v.get::<gst::Caps>().ok());
            let video = caps
                .as_ref()
                .and_then(|c| c.structure(0))
                .and_then(|s| s.get::<&str>("media").ok())
                .is_some_and(|m| m == "video");
            Some(video.to_value())
        });
        let weak = pipeline.downgrade();
        let (connected, refused) = (connected.clone(), refused.clone());
        src.connect_pad_added(move |src, pad| {
            let Some(pipeline) = weak.upgrade() else {
                return;
            };
            let Some(sink) = pipeline
                .by_name(VIDEO_IN)
                .and_then(|q| q.static_pad("sink"))
            else {
                return;
            };
            if sink.is_linked() {
                return;
            }
            let rtp = pad.current_caps().or_else(|| pad.allowed_caps());
            let s = rtp.as_ref().and_then(|c| c.structure(0));
            if s.and_then(|s| s.get::<&str>("media").ok()) != Some("video") {
                return;
            }
            let encoding = s
                .and_then(|s| s.get::<&str>("encoding-name").ok())
                .unwrap_or_default();
            let fail = |why: String| {
                *refused.lock().unwrap() = Some(why.clone());
                gst::element_error!(src, gst::StreamError::CodecNotFound, ("{}", why));
            };
            let desc = match decoder(encoding, codec, caps) {
                Ok(d) => d,
                Err(why) => return fail(why),
            };
            let bin = match gst::parse::bin_from_description(&desc, true) {
                Ok(b) => b,
                Err(e) => return fail(format!("can't decode the camera's {encoding}: {e}")),
            };
            let queue = sink.parent_element();
            let linked = pipeline.add(&bin).is_ok()
                && bin.static_pad("sink").is_some_and(|p| pad.link(&p).is_ok())
                && queue.is_some_and(|q| bin.link(&q).is_ok())
                && bin.sync_state_with_parent().is_ok();
            if linked {
                connected.store(true, Ordering::Relaxed);
            } else {
                fail(format!(
                    "can't decode the camera's {encoding}: the decoder wouldn't link"
                ));
            }
        });
        Ok(())
    })
}

#[cfg(feature = "gst")]
/// An RTSP camera as a supervised unit.
pub struct RtspUnit {
    inner: PipelineUnit,
    host: String,
    port: u16,
    credentials_ref: Option<String>,
    secrets: Option<Secrets>,
    login: Login,
    connected: Arc<AtomicBool>,
    refused: Arc<Mutex<Option<String>>>,
    stalled_since: Option<Instant>,
}

#[cfg(feature = "gst")]
impl RtspUnit {
    /// A camera at `uri`, its pipeline `desc` from [`pipeline`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        desc: String,
        stall: Duration,
        uri: &str,
        codec: RtspCodec,
        caps: MediaCaps,
        credentials_ref: Option<String>,
        secrets: Option<Secrets>,
    ) -> Self {
        let (host, port) = host_port(uri).unwrap_or_else(|| ("the camera".into(), 554));
        let login: Login = Arc::default();
        let connected = Arc::new(AtomicBool::new(false));
        let refused: Arc<Mutex<Option<String>>> = Arc::default();
        let inner = PipelineUnit::new(desc, stall).with_setup(setup(
            login.clone(),
            codec,
            caps,
            connected.clone(),
            refused.clone(),
        ));
        Self {
            inner,
            host,
            port,
            credentials_ref,
            secrets,
            login,
            connected,
            refused,
            stalled_since: None,
        }
    }

    /// Hand each frame to `hook` instead of the mailbox (a source host).
    pub fn on_frame(mut self, hook: Option<crate::frames::FrameHook>) -> Self {
        self.inner = self.inner.on_frame(hook);
        self
    }

    pub fn mailbox(&self) -> Mailbox {
        self.inner.mailbox()
    }

    /// The login from `credentials_ref`, looked up again at each start so a changed one is
    /// picked up by the next retry.
    fn resolve_login(&self) -> Result<Option<(String, String)>, String> {
        let Some(reference) = &self.credentials_ref else {
            return Ok(None);
        };
        let secrets = self
            .secrets
            .as_ref()
            .ok_or("camera login: nothing here can look up credentials_ref")?;
        let stored = secrets(reference).map_err(|e| format!("camera login: {e}"))?;
        split_login(&stored)
            .map(Some)
            .map_err(|e| format!("camera login `{reference}`: {e}"))
    }

    fn reason(&self, raw: &str) -> String {
        let login = self.login.lock().unwrap();
        let why = match self.refused.lock().unwrap().clone() {
            Some(r) => r,
            None => explain(
                raw,
                self.connected.load(Ordering::Relaxed),
                &self.host,
                self.port,
                login.is_some(),
            ),
        };
        scrub(&why, login.as_ref())
    }
}

#[cfg(feature = "gst")]
impl Unit for RtspUnit {
    fn start(&mut self) -> Result<(), String> {
        self.stalled_since = None;
        self.connected.store(false, Ordering::Relaxed);
        *self.refused.lock().unwrap() = None;
        *self.login.lock().unwrap() = self.resolve_login()?;
        self.inner.start().map_err(|e| self.reason(&e))
    }

    fn stop(&mut self) {
        self.inner.stop();
    }

    fn health(&mut self) -> UnitHealth {
        match self.inner.health() {
            UnitHealth::Failed(raw) => {
                self.stalled_since = None;
                UnitHealth::Failed(self.reason(&raw))
            }
            UnitHealth::Stalled => {
                let since = *self.stalled_since.get_or_insert_with(Instant::now);
                let gone = since.elapsed();
                if self.connected.load(Ordering::Relaxed) && gone >= CONNECTED_GRACE {
                    // The SRT camera's wording, which the stuck-camera check counts (#509).
                    UnitHealth::Failed(format!(
                        "connected, but no video from {} for {} s",
                        self.host,
                        gone.as_secs()
                    ))
                } else {
                    UnitHealth::Stalled
                }
            }
            h => {
                self.stalled_since = None;
                h
            }
        }
    }

    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.inner.metrics()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_port_come_from_the_uri() {
        let hp = |u| host_port(u);
        assert_eq!(
            hp("rtsp://192.0.2.64:554/Streaming/Channels/101"),
            Some(("192.0.2.64".into(), 554))
        );
        assert_eq!(hp("rtsp://cam.lan/h264"), Some(("cam.lan".into(), 554)));
        assert_eq!(hp("rtsps://cam.lan/x"), Some(("cam.lan".into(), 322)));
        assert_eq!(
            hp("rtsp://[fd00::64]:8554/live"),
            Some(("fd00::64".into(), 8554))
        );
        assert_eq!(hp("rtsp://[fd00::64]/live"), Some(("fd00::64".into(), 554)));
        assert_eq!(
            hp("rtsp://u:p@cam.lan:10554/x"),
            Some(("cam.lan".into(), 10554))
        );
        assert_eq!(hp("rtsp:///x"), None);
        assert_eq!(hp("srt://h:1"), None);
    }

    #[test]
    fn the_description_has_the_uri_transport_and_latency_but_no_login() {
        let d = pipeline(
            "rtsp://192.0.2.64/Streaming/Channels/101",
            RtspTransport::Tcp,
            150,
            "TAIL",
        );
        assert!(
            d.starts_with(
                "rtspsrc name=cw-rtsp location=\"rtsp://192.0.2.64/Streaming/Channels/101\" \
                 protocols=tcp latency=150 drop-on-latency=true"
            ),
            "{d}"
        );
        assert!(d.ends_with("queue name=cw-rtsp-video max-size-time=500000000 ! TAIL"));
        assert!(!d.contains("user-"), "{d}");
        let udp = pipeline("rtsp://h/x", RtspTransport::Udp, 80, "T");
        assert!(udp.contains(" protocols=udp latency=80 "), "{udp}");
    }

    #[test]
    fn the_decoder_follows_the_srt_cameras_policy() {
        let sw = MediaCaps::default();
        let va = MediaCaps { va: true, ..sw };
        let va_decode = MediaCaps {
            va: true,
            va_decode: true,
            ..sw
        };
        let auto = RtspCodec::Auto;
        assert_eq!(
            decoder("H264", auto, sw).unwrap(),
            "rtph264depay ! h264parse ! avdec_h264"
        );
        assert_eq!(
            decoder("H265", auto, sw).unwrap(),
            "rtph265depay ! h265parse ! avdec_h265"
        );
        assert_eq!(
            decoder("H265", RtspCodec::Hevc, va).unwrap(),
            "rtph265depay ! h265parse ! vah265dec"
        );
        assert!(decodes_to_va(va) && !decodes_to_va(va_decode) && !decodes_to_va(sw));
        assert_eq!(
            decoder("H264", RtspCodec::H264, va_decode).unwrap(),
            "rtph264depay ! h264parse ! vah264dec ! video/x-raw"
        );
    }

    #[test]
    fn mjpeg_is_refused_and_never_reaches_va_jpeg() {
        let va_jpeg = MediaCaps {
            va: true,
            va_jpeg: true,
            ..MediaCaps::default()
        };
        for enc in ["JPEG", "jpeg", "MJPEG"] {
            let e = decoder(enc, RtspCodec::Auto, va_jpeg).unwrap_err();
            assert!(e.starts_with("the camera sends MJPEG"), "{e}");
        }
        assert!(decoder("MP4V-ES", RtspCodec::Auto, va_jpeg).is_err());
    }

    #[test]
    fn a_codec_that_doesnt_match_says_what_to_set() {
        assert_eq!(
            decoder("H265", RtspCodec::H264, MediaCaps::default()).unwrap_err(),
            "the camera sends H.265, but the source says codec = \"h264\": set codec = \"hevc\" or \"auto\""
        );
    }

    #[test]
    fn the_login_is_scrubbed_from_every_reason() {
        let login = ("admin".to_string(), "hunter2-secret".to_string());
        let raw = "Could not open rtsp://admin:hunter2-secret@cam/x (user admin)";
        let s = scrub(raw, Some(&login));
        assert!(!s.contains("hunter2") && !s.contains("admin"), "{s}");
        assert_eq!(s, "Could not open rtsp://***:***@cam/x (user ***)");
        assert_eq!(scrub(raw, None), raw);
    }

    #[test]
    fn failures_read_as_plain_english() {
        let e = |raw, connected, login| explain(raw, connected, "192.0.2.64", 554, login);
        assert_eq!(
            e(
                "Not authorized to access resource. (Unauthorized (401))",
                false,
                true
            ),
            "192.0.2.64 turned the login down: check the user and password in credentials_ref"
        );
        assert_eq!(
            e("Unauthorized", false, false),
            "192.0.2.64 wants a login: set credentials_ref"
        );
        assert_eq!(
            e("Not found (404)", false, true),
            "192.0.2.64 has no stream at that path: check the uri's path"
        );
        assert_eq!(
            e(
                "Could not open resource for reading and writing. (Failed to connect.)",
                false,
                false
            ),
            "can't connect to 192.0.2.64:554: is the camera on and on the network?"
        );
        assert_eq!(e("something else", false, false), "something else");
    }

    #[cfg(feature = "gst")]
    #[test]
    fn a_login_that_wont_resolve_fails_the_start_without_showing_it() {
        let secrets: Secrets = Arc::new(|r| match r {
            "env:GOOD" => Ok("admin:hunter2-secret".into()),
            "env:BAD" => Ok("hunter2-no-colon".into()),
            _ => Err("not in the keyring".into()),
        });
        let unit = |r: &str| {
            RtspUnit::new(
                "fakesrc".into(),
                Duration::from_secs(2),
                "rtsp://192.0.2.64/x",
                RtspCodec::Auto,
                MediaCaps::default(),
                Some(r.into()),
                Some(secrets.clone()),
            )
        };
        assert_eq!(
            unit("env:GOOD").resolve_login().unwrap(),
            Some(("admin".into(), "hunter2-secret".into()))
        );
        let e = unit("env:BAD").start().unwrap_err();
        assert_eq!(
            e,
            "camera login `env:BAD`: the stored login isn't user:password"
        );
        assert_eq!(
            unit("keyring:castwright/cam").start().unwrap_err(),
            "camera login: not in the keyring"
        );
    }
}

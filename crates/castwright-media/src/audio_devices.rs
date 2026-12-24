// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a `pipewire-audio` source can capture, for the desks' pickers: what the system is
//! playing, every input and every output, read from `pw-dump`. And what an `app-audio` source
//! can capture: every app with a playback stream (#481). On macOS, what an
//! `audio-input` source can capture: CoreAudio's inputs, by unique ID (#358).

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::DEFAULT_MONITOR_NAMES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// Whatever the default output plays, following it when it changes.
    System,
    /// A mic, a capture card's audio, a tuner's input.
    Input,
    /// What one output plays (its monitor).
    Output,
    /// One app's playback, for an `app-audio` source (#481).
    App,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub kind: DeviceKind,
    /// The value for a source's `node`.
    pub node: String,
    /// A name for people: PipeWire's description.
    pub name: String,
    /// The system's default input or output right now. For System audio: the output it's
    /// following, by name.
    pub default: bool,
    pub following: Option<String>,
    /// For an app: the value for an `app-audio` source's `app` is in `node`; this says how
    /// many streams it has and whether it's playing.
    pub app: Option<crate::app_audio::App>,
}

/// How long `pw-dump` gets before the list comes back with System audio only.
const PW_DUMP_TIMEOUT: Duration = Duration::from_secs(3);

/// System audio first, then inputs, then outputs, each by name, then apps. Without PipeWire (or when
/// `pw-dump` fails) only System audio is listed, on Linux, and nothing elsewhere.
pub fn list() -> Vec<AudioDevice> {
    #[cfg(all(feature = "gst", target_os = "macos"))]
    return coreaudio::list();
    #[allow(unreachable_code)]
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    match pw_dump() {
        Some(dump) => from_dump(&dump),
        None => from_dump(&Value::Array(Vec::new())),
    }
}

/// Everything PipeWire has, as `pw-dump` puts it; `None` without PipeWire or when it doesn't
/// answer in time.
pub fn pw_dump() -> Option<Value> {
    let mut child = Command::new("pw-dump")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        out.read_to_end(&mut buf).map(|_| buf)
    });
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() < PW_DUMP_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let buf = reader.join().ok()?.ok()?;
    serde_json::from_slice(&buf).ok()
}

/// A name for people. PipeWire's description, except for a screen's audio: there the
/// description names the GPU's audio controller and the nick names the screen, so it's the
/// nick and which port ("LG TV (HDMI 2)").
fn display_name(p: &Value, node: &str) -> String {
    let get = |k: &str| p[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let desc = get("node.description");
    if let (Some(d), Some(nick)) = (desc, get("node.nick"))
        && (d.contains("HDMI") || d.contains("DisplayPort"))
    {
        let port = d.rfind('(').filter(|_| d.ends_with(')')).map(|i| &d[i..]);
        return match port {
            Some(port) => format!("{nick} {port}"),
            None => nick.to_string(),
        };
    }
    desc.or_else(|| get("node.nick"))
        .unwrap_or(node)
        .to_string()
}

/// The list from a `pw-dump` document.
pub fn from_dump(dump: &Value) -> Vec<AudioDevice> {
    let objects = dump.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut default_sink = None;
    let mut default_source = None;
    for o in objects {
        let is_default_meta = o["type"].as_str().is_some_and(|t| t.ends_with(":Metadata"))
            && o["props"]["metadata.name"] == "default";
        if !is_default_meta {
            continue;
        }
        for m in o["metadata"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let name = m["value"]["name"].as_str().map(str::to_string);
            match m["key"].as_str() {
                Some("default.audio.sink") => default_sink = name,
                Some("default.audio.source") => default_source = name,
                _ => {}
            }
        }
    }
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for o in objects {
        if !o["type"].as_str().is_some_and(|t| t.ends_with(":Node")) {
            continue;
        }
        let p = &o["info"]["props"];
        let Some(node) = p["node.name"].as_str() else {
            continue;
        };
        // The guest send's own mic and sink (#484): captured, it would feed itself.
        if node.starts_with(castwright_core::audio::GUEST_SOURCE_NODE) {
            continue;
        }
        let name = display_name(p, node);
        match p["media.class"].as_str() {
            Some(c) if c.starts_with("Audio/Source") => inputs.push(AudioDevice {
                kind: DeviceKind::Input,
                node: node.to_string(),
                name,
                default: default_source.as_deref() == Some(node),
                following: None,
                app: None,
            }),
            Some(c) if c.starts_with("Audio/Sink") => outputs.push(AudioDevice {
                kind: DeviceKind::Output,
                node: format!("{node}.monitor"),
                name,
                default: default_sink.as_deref() == Some(node),
                following: None,
                app: None,
            }),
            _ => {}
        }
    }
    let following = outputs.iter().find(|d| d.default).map(|d| d.name.clone());
    inputs.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
    outputs.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
    let mut all = vec![AudioDevice {
        kind: DeviceKind::System,
        node: DEFAULT_MONITOR_NAMES[0].to_string(),
        name: "System audio".to_string(),
        default: false,
        following,
        app: None,
    }];
    all.extend(inputs);
    all.extend(outputs);
    all.extend(
        crate::app_audio::apps(dump)
            .into_iter()
            .map(|a| AudioDevice {
                kind: DeviceKind::App,
                node: a.app.clone(),
                name: a.name.clone(),
                default: false,
                following: None,
                app: Some(a),
            }),
    );
    all
}

/// A USB device as sysfs names it: `idVendor` and `product`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub vendor: String,
    pub product: String,
}

/// What's on USB now, from sysfs. Empty off Linux.
pub fn usb_devices() -> Vec<UsbDevice> {
    let Ok(dir) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    let read = |p: std::path::PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
    };
    dir.flatten()
        .filter_map(|e| {
            Some(UsbDevice {
                vendor: read(e.path().join("idVendor"))?,
                product: read(e.path().join("product")).unwrap_or_default(),
            })
        })
        .collect()
}

/// Why a `pipewire-audio` input won't open, read from the system now: `None` when its node is
/// there (the failure is something else) or PipeWire can't be asked (castwright#466).
pub fn missing_input(node: &str) -> Option<String> {
    let dump = pw_dump()?;
    let inputs: Vec<String> = from_dump(&dump)
        .into_iter()
        .filter(|d| d.kind == DeviceKind::Input)
        .map(|d| d.node)
        .collect();
    explain_missing(node, &inputs, &usb_devices())
}

/// The DJI Mic's USB receiver (`2ca3:4011`, "Wireless Mic Rx"). When its transmitter dies it
/// stays on USB but drops its audio input, until its button is held for 5 s with the TX on
/// again (seen on the bench, 2026-12-11).
fn dji_receiver(node: &str) -> bool {
    node.contains("DJI") && node.contains("Wireless_Mic_Rx")
}

/// [`missing_input`] for a given list of PipeWire inputs and USB devices.
pub fn explain_missing(node: &str, inputs: &[String], usb: &[UsbDevice]) -> Option<String> {
    if crate::audio_target(node) != crate::AudioTarget::Input(node)
        || inputs.iter().any(|i| i == node)
    {
        return None;
    }
    if dji_receiver(node) {
        let plugged = usb
            .iter()
            .any(|d| d.vendor == "2ca3" && d.product.contains("Mic Rx"));
        return Some(if plugged {
            format!(
                "the DJI receiver is plugged in but has no audio input: {}. \
                 Once the TX is on, hold the receiver's button for 5 s",
                castwright_core::audio::LOST_TRANSMITTER
            )
        } else {
            castwright_core::audio::RECEIVER_UNPLUGGED.into()
        });
    }
    Some(format!(
        "{} ({node}): the device is unplugged, or not offering audio right now",
        castwright_core::audio::INPUT_GONE
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_input_says_why() {
        let dji =
            "alsa_input.usb-DJI_Technology_Co.__Ltd._Wireless_Mic_Rx_XSP12345678B-01.analog-stereo";
        let rx = UsbDevice {
            vendor: "2ca3".into(),
            product: "Wireless Mic Rx".into(),
        };
        let hub = UsbDevice {
            vendor: "1d6b".into(),
            product: "xHCI Host Controller".into(),
        };
        assert_eq!(
            explain_missing(dji, &[dji.into()], std::slice::from_ref(&rx)),
            None,
            "it's there"
        );
        let lost = explain_missing(dji, &[], &[hub.clone(), rx]).unwrap();
        assert!(
            lost.contains("lost its transmitter") && lost.contains("5 s"),
            "{lost}"
        );
        assert_eq!(
            explain_missing(dji, &[], std::slice::from_ref(&hub)).unwrap(),
            "the DJI receiver isn't plugged in"
        );
        let other = explain_missing("alsa_input.usb-Shure_MV7", &[], &[hub]).unwrap();
        assert!(
            other.starts_with("its input isn't there (alsa_input.usb-Shure_MV7)"),
            "{other}"
        );
        assert_eq!(
            explain_missing("alsa_output.x.monitor", &[], &[]),
            None,
            "outputs aren't inputs"
        );
        assert_eq!(explain_missing(DEFAULT_MONITOR_NAMES[0], &[], &[]), None);
        // Each of these is a mic gone, for the strip's `lost` (castwright#611).
        for why in [&lost, &other, "the DJI receiver isn't plugged in"] {
            assert!(castwright_core::audio::input_gone(why), "{why}");
        }
        assert!(!castwright_core::audio::input_gone(
            "won't play: no pipewiresrc"
        ));
    }
    use serde_json::json;

    fn node(class: &str, name: &str, desc: &str) -> Value {
        json!({"type": "PipeWire:Interface:Node",
               "info": {"props": {"media.class": class, "node.name": name, "node.description": desc}}})
    }

    fn dump() -> Value {
        json!([
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"},
             "metadata": [
                {"subject": 0, "key": "default.audio.sink", "value": {"name": "hdmi"}},
                {"subject": 0, "key": "default.audio.source", "value": {"name": "mic"}}
             ]},
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "settings"},
             "metadata": [{"key": "default.audio.sink", "value": {"name": "nope"}}]},
            node("Audio/Sink", "hdmi", "LG TV"),
            node("Audio/Sink", "jack", "Analog out"),
            node("Audio/Source", "mic", "DJI Mic"),
            node("Audio/Source", "tuner", "ClearClick"),
            node("Audio/Source/Virtual", "remap", "A remap"),
            node("Stream/Output/Audio", "firefox", "Firefox"),
            {"type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Stream/Output/Audio", "node.name": "spotify",
                "application.name": "Spotify", "application.process.binary": "spotify"}}},
            node("Video/Source", "cam", "Camera"),
            node("Audio/Source", "castwright-guest", "Castwright guest"),
            node("Audio/Sink", "castwright-guest-send", "Castwright guest (send)"),
            {"type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink"}}},
            {"type": "PipeWire:Interface:Port", "info": {}}
        ])
    }

    #[test]
    fn system_audio_first_then_inputs_then_outputs() {
        let l = from_dump(&dump());
        let rows: Vec<_> = l
            .iter()
            .map(|d| (d.kind, d.node.as_str(), d.name.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                (DeviceKind::System, "@DEFAULT_MONITOR@", "System audio"),
                (DeviceKind::Input, "remap", "A remap"),
                (DeviceKind::Input, "tuner", "ClearClick"),
                (DeviceKind::Input, "mic", "DJI Mic"),
                (DeviceKind::Output, "jack.monitor", "Analog out"),
                (DeviceKind::Output, "hdmi.monitor", "LG TV"),
                (DeviceKind::App, "spotify", "Spotify"),
            ]
        );
    }

    #[test]
    fn apps_come_last_keyed_for_an_app_audio_source() {
        let l = from_dump(&dump());
        let last = l.last().unwrap();
        assert_eq!(
            last.app,
            Some(crate::app_audio::App {
                app: "spotify".into(),
                name: "Spotify".into(),
                streams: 1,
                playing: true,
            })
        );
        assert!(!last.default && last.following.is_none());
        assert!(
            l.iter()
                .filter(|d| d.kind != DeviceKind::App)
                .all(|d| d.app.is_none())
        );
    }

    #[test]
    fn defaults_and_what_system_audio_follows() {
        let l = from_dump(&dump());
        assert_eq!(l[0].following.as_deref(), Some("LG TV"));
        let defaults: Vec<_> = l
            .iter()
            .filter(|d| d.default)
            .map(|d| d.node.as_str())
            .collect();
        assert_eq!(defaults, ["mic", "hdmi.monitor"]);
    }

    #[test]
    fn every_listed_node_opens_as_what_it_says() {
        for d in from_dump(&dump()) {
            let want = match d.kind {
                DeviceKind::System => crate::AudioTarget::DefaultOutput,
                DeviceKind::Input => crate::AudioTarget::Input(&d.node),
                DeviceKind::Output => {
                    crate::AudioTarget::Output(d.node.trim_end_matches(".monitor"))
                }
                DeviceKind::App => continue,
            };
            assert_eq!(crate::audio_target(&d.node), want, "{d:?}");
        }
    }

    #[test]
    fn a_screens_audio_is_named_after_the_screen() {
        let mut d = dump();
        d.as_array_mut().unwrap().push(json!({"type": "PipeWire:Interface:Node", "info": {"props": {
            "media.class": "Audio/Sink", "node.name": "hdmi2", "node.nick": "LG TV",
            "node.description": "Raven/Raven2/Fenghuang HDMI/DP Audio Controller Digital Stereo (HDMI 2)"}}}));
        d.as_array_mut().unwrap().push(
            json!({"type": "PipeWire:Interface:Node", "info": {"props": {
            "media.class": "Audio/Source", "node.name": "tuner2", "node.nick": "ClearClick",
            "node.description": "ClearClick Mono"}}}),
        );
        let l = from_dump(&d);
        let name = |n: &str| l.iter().find(|x| x.node == n).unwrap().name.clone();
        assert_eq!(name("hdmi2.monitor"), "LG TV (HDMI 2)");
        assert_eq!(
            name("tuner2"),
            "ClearClick Mono",
            "other devices keep their description"
        );
    }

    #[test]
    fn no_pipewire_still_offers_system_audio() {
        let l = from_dump(&json!(null));
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].kind, DeviceKind::System);
        assert_eq!(l[0].following, None);
    }
}

/// CoreAudio's inputs through GStreamer's device provider: no microphone permission needed to
/// list them. `node` is the unique ID an `audio-input` source's `device` takes.
#[cfg(all(feature = "gst", target_os = "macos"))]
mod coreaudio {
    use gstreamer as gst;
    use gstreamer::prelude::*;

    use super::{AudioDevice, DeviceKind};

    pub fn list() -> Vec<AudioDevice> {
        if gst::init().is_err() {
            return Vec::new();
        }
        let Some(provider) = gst::DeviceProviderFactory::by_name("osxaudiodeviceprovider") else {
            return Vec::new();
        };
        let mut out: Vec<AudioDevice> = provider
            .devices()
            .iter()
            .filter(|d| d.device_class() == "Audio/Source")
            .filter_map(|d| {
                let props = d.properties()?;
                Some(AudioDevice {
                    kind: DeviceKind::Input,
                    node: props.get::<String>("unique-id").ok()?,
                    name: d.display_name().to_string(),
                    default: props.get::<bool>("is-default").unwrap_or(false),
                    following: None,
                    app: None,
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn inputs_have_unique_ids_and_names() {
            for d in super::list() {
                assert!(!d.node.is_empty() && !d.name.is_empty(), "{d:?}");
            }
        }
    }
}

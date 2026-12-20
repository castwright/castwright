// SPDX-License-Identifier: AGPL-3.0-or-later
//! One application's audio as its own strip (castwright#481): an `app-audio` source.
//!
//! The source's pipeline holds a PipeWire capture stream that never connects on its own
//! (`autoconnect=false`), named after the source ([`capture_node`]). The engine reads
//! `pw-dump` every [`EVERY`] and links every playback stream (`Stream/Output/Audio`) of the
//! app to it, port by port ([`plan`]). So:
//!
//! - **The app still plays where it was playing.** Its stream keeps its own link to the
//!   speakers or headphones; the strip's link is one more, out of the same ports.
//! - **Several streams mix in PipeWire.** Links into one input port add up.
//! - **A restarted app comes back on its own.** Its new stream is a new node with a new id,
//!   matched by the app's name or binary and linked on the next read. A stream that ends takes
//!   its links with it.
//! - **Nothing else gets in.** The capture stream is only ever linked to the app's streams:
//!   no session manager links it to the default input.
//!
//! The pipeline itself never changes as streams come and go: it mixes the capture with
//! generated silence on the system clock, so the strip runs on, silent, while the app isn't
//! playing (`input: "idle"`).

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;

/// How often the engine reads `pw-dump` to link new streams and say whether each app plays.
pub const EVERY: Duration = Duration::from_secs(1);

/// The capture stream's PipeWire node name for source `id`: what [`plan`] links the app's
/// streams to.
pub fn capture_node(id: &str) -> String {
    let id: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("castwright-app.{id}")
}

/// One application that's playing, or holding a playback stream open, for the pickers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// The value for an `app-audio` source's `app`: the binary, lower case, or the app's name
    /// when PipeWire doesn't know the binary.
    pub app: String,
    /// The app's own name for itself (`application.name`).
    pub name: String,
    /// Its playback streams right now.
    pub streams: usize,
    /// Whether any of them is running.
    pub playing: bool,
}

/// What [`plan`] found for one `app-audio` source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    pub source: String,
    /// The app's playback streams (node ids).
    pub streams: Vec<u64>,
    /// Whether any of them is running.
    pub playing: bool,
    /// Whether the source's capture stream is there to link to.
    pub capture: bool,
    /// Links to make, `(output port id, input port id)`: the app's ports to the capture's.
    pub links: Vec<(u64, u64)>,
}

/// An object's props, wherever `pw-dump` keeps them.
fn props(o: &Value) -> &Value {
    &o["info"]["props"]
}

fn is(o: &Value, ty: &str) -> bool {
    o["type"]
        .as_str()
        .is_some_and(|t| t.strip_prefix("PipeWire:Interface:") == Some(ty))
}

fn text<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p[k].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// The app behind a playback stream: `(key, name)`. `None` for anything that isn't one, or
/// that doesn't say which app it is, and for Castwright's own playback (a feedback loop).
fn stream_app(o: &Value) -> Option<(String, String)> {
    if !is(o, "Node") {
        return None;
    }
    let p = props(o);
    if p["media.class"].as_str() != Some("Stream/Output/Audio") {
        return None;
    }
    let binary = text(p, "application.process.binary");
    let name = text(p, "application.name");
    let key = binary.or(name)?.to_lowercase();
    if key.starts_with("castwright") {
        return None;
    }
    Some((key, name.or(binary)?.to_string()))
}

/// Whether a playback stream belongs to `app`: its name or binary, any case.
fn matches(o: &Value, app: &str) -> bool {
    let p = props(o);
    let app = app.trim().to_lowercase();
    !app.is_empty()
        && stream_app(o).is_some()
        && ["application.name", "application.process.binary"]
            .iter()
            .any(|k| text(p, k).is_some_and(|v| v.to_lowercase() == app))
}

fn running(o: &Value) -> bool {
    o["info"]["state"].as_str() == Some("running")
}

/// Every app with a playback stream, by [`App::app`].
pub fn apps(dump: &Value) -> Vec<App> {
    let objects = dump.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out: Vec<App> = Vec::new();
    for o in objects {
        let Some((key, name)) = stream_app(o) else {
            continue;
        };
        match out.iter_mut().find(|a| a.app == key) {
            Some(a) => {
                a.streams += 1;
                a.playing |= running(o);
            }
            None => out.push(App {
                app: key,
                name,
                streams: 1,
                playing: running(o),
            }),
        }
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.app.cmp(&b.app))
    });
    out
}

/// A node's audio ports in one direction: `(port id, channel)`. Monitor ports are left out.
fn ports(objects: &[Value], node: u64, direction: &str) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = objects
        .iter()
        .filter(|o| is(o, "Port"))
        .filter(|o| o["info"]["direction"].as_str() == Some(direction))
        .filter(|o| props(o)["node.id"].as_u64() == Some(node))
        .filter(|o| props(o)["port.monitor"].as_bool() != Some(true))
        .filter_map(|o| {
            let id = o["id"].as_u64()?;
            let p = props(o);
            let ch = text(p, "audio.channel")
                .or_else(|| text(p, "port.name"))
                .unwrap_or_default();
            Some((id, ch.to_string()))
        })
        .collect();
    out.sort();
    out
}

/// Which output port goes to which input port: the same channel, a mono output to every
/// input, and anything to a mono capture. A channel the capture doesn't have (a surround
/// stream's centre) is left out.
pub fn pair(outs: &[(u64, String)], ins: &[(u64, String)]) -> Vec<(u64, u64)> {
    let mut links = Vec::new();
    for (o, och) in outs {
        let same: Vec<u64> = ins
            .iter()
            .filter(|(_, ich)| ich == och)
            .map(|(i, _)| *i)
            .collect();
        let to = if !same.is_empty() {
            same
        } else if och == "MONO" || ins.len() == 1 {
            ins.iter().map(|(i, _)| *i).collect()
        } else {
            Vec::new()
        };
        links.extend(to.into_iter().map(|i| (*o, i)));
    }
    links
}

/// For each `(source id, app)`: the app's streams, whether it's playing, and the links still
/// to make from its streams to the source's capture stream.
pub fn plan(dump: &Value, wanted: &[(String, String)]) -> Vec<AppState> {
    let objects = dump.as_array().map(Vec::as_slice).unwrap_or_default();
    let linked: BTreeSet<(u64, u64)> = objects
        .iter()
        .filter(|o| is(o, "Link"))
        .filter_map(|o| {
            let i = &o["info"];
            Some((i["output-port-id"].as_u64()?, i["input-port-id"].as_u64()?))
        })
        .collect();
    wanted
        .iter()
        .map(|(source, app)| {
            let streams: Vec<&Value> = objects.iter().filter(|o| matches(o, app)).collect();
            let name = capture_node(source);
            let captures: Vec<u64> = objects
                .iter()
                .filter(|o| is(o, "Node"))
                .filter(|o| props(o)["node.name"].as_str() == Some(name.as_str()))
                .filter(|o| props(o)["media.class"].as_str() == Some("Stream/Input/Audio"))
                .filter_map(|o| o["id"].as_u64())
                .collect();
            let mut links = Vec::new();
            for c in &captures {
                let ins = ports(objects, *c, "input");
                for s in &streams {
                    let Some(id) = s["id"].as_u64() else { continue };
                    links.extend(
                        pair(&ports(objects, id, "output"), &ins)
                            .into_iter()
                            .filter(|l| !linked.contains(l)),
                    );
                }
            }
            AppState {
                source: source.clone(),
                streams: streams.iter().filter_map(|s| s["id"].as_u64()).collect(),
                playing: streams.iter().any(|s| running(s)),
                capture: !captures.is_empty(),
                links,
            }
        })
        .collect()
}

/// Make a link with `pw-link`, by port ids. It lingers: it lasts until either port goes, with
/// no process holding it. A link that's already there counts as made.
pub fn link(output: u64, input: u64) -> Result<(), String> {
    let out = std::process::Command::new("pw-link")
        .arg(output.to_string())
        .arg(input.to_string())
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("pw-link: {e}"))?;
    let err = String::from_utf8_lossy(&out.stderr);
    if out.status.success() || err.contains("File exists") {
        Ok(())
    } else {
        Err(format!("pw-link {output} {input}: {}", err.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stream(id: u64, name: &str, binary: &str, state: &str) -> Value {
        json!({"id": id, "type": "PipeWire:Interface:Node", "info": {"state": state, "props": {
            "media.class": "Stream/Output/Audio", "node.name": format!("{binary}.{id}"),
            "application.name": name, "application.process.binary": binary}}})
    }

    fn port(id: u64, node: u64, direction: &str, ch: &str) -> Value {
        json!({"id": id, "type": "PipeWire:Interface:Port", "info": {"direction": direction,
            "props": {"node.id": node, "audio.channel": ch,
                      "port.name": format!("{}_{ch}", if direction == "input" { "input" } else { "output" })}}})
    }

    fn capture(id: u64, source: &str) -> Value {
        json!({"id": id, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
            "media.class": "Stream/Input/Audio", "node.name": capture_node(source)}}})
    }

    fn link_obj(out: u64, inp: u64) -> Value {
        json!({"id": 9000 + out * 10 + inp, "type": "PipeWire:Interface:Link",
               "info": {"output-port-id": out, "input-port-id": inp}})
    }

    /// Spotify playing, Firefox with two tabs' streams (one paused), Discord in a call, a
    /// mic, the speakers, and the music strip's capture stream.
    fn dump() -> Value {
        json!([
            {"id": 30, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Audio/Sink", "node.name": "alsa_output.speakers"}}},
            {"id": 31, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Audio/Source", "node.name": "alsa_input.mic"}}},
            port(310, 31, "output", "MONO"),
            stream(40, "Spotify", "spotify", "running"),
            port(401, 40, "output", "FL"),
            port(402, 40, "output", "FR"),
            stream(50, "Firefox", "firefox", "running"),
            port(501, 50, "output", "FL"),
            port(502, 50, "output", "FR"),
            stream(51, "Firefox", "firefox", "idle"),
            port(511, 51, "output", "FL"),
            port(512, 51, "output", "FR"),
            stream(60, "WEBRTC VoiceEngine", "Discord", "running"),
            port(601, 60, "output", "MONO"),
            // Castwright's own monitor playback is never an app to capture.
            stream(70, "castwright-engine", "castwright-engine", "running"),
            // A stream that won't say whose it is.
            {"id": 80, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Stream/Output/Audio", "node.name": "anon"}}},
            capture(90, "music"),
            port(901, 90, "input", "FL"),
            port(902, 90, "input", "FR"),
            capture(91, "web"),
            port(911, 91, "input", "FL"),
            port(912, 91, "input", "FR"),
            capture(92, "call"),
            port(921, 92, "input", "FL"),
            port(922, 92, "input", "FR"),
            // Spotify's own link to the speakers: left alone.
            link_obj(401, 3001),
            // Firefox's first stream is already linked to the strip.
            link_obj(501, 911),
            link_obj(502, 912),
        ])
    }

    fn want(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(s, a)| (s.to_string(), a.to_string()))
            .collect()
    }

    #[test]
    fn apps_are_listed_once_each_by_binary() {
        let a = apps(&dump());
        let rows: Vec<_> = a
            .iter()
            .map(|a| (a.app.as_str(), a.name.as_str(), a.streams, a.playing))
            .collect();
        assert_eq!(
            rows,
            [
                ("firefox", "Firefox", 2, true),
                ("spotify", "Spotify", 1, true),
                ("discord", "WEBRTC VoiceEngine", 1, true),
            ]
        );
    }

    #[test]
    fn an_app_is_matched_by_name_or_binary_in_any_case() {
        let d = dump();
        let streams = |app: &str| plan(&d, &want(&[("x", app)]))[0].streams.clone();
        assert_eq!(streams("spotify"), [40]);
        assert_eq!(streams("Spotify"), [40]);
        assert_eq!(streams("SPOTIFY"), [40]);
        assert_eq!(streams("discord"), [60]);
        assert_eq!(streams("webrtc voiceengine"), [60]);
        assert_eq!(streams("firefox"), [50, 51]);
        assert!(streams("spot").is_empty(), "no partial matches");
        assert!(streams("").is_empty());
        assert!(streams("castwright-engine").is_empty(), "never our own");
    }

    #[test]
    fn every_stream_of_the_app_is_linked_to_its_capture_and_nothing_else() {
        let p = plan(
            &dump(),
            &want(&[
                ("music", "spotify"),
                ("web", "firefox"),
                ("call", "discord"),
            ]),
        );
        assert_eq!(p[0].links, [(401, 901), (402, 902)]);
        assert!(p[0].playing && p[0].capture);
        // The first Firefox stream is already linked; the second one, paused, still is, so
        // it's heard the moment it plays.
        assert_eq!(p[1].links, [(511, 911), (512, 912)]);
        assert!(p[1].playing);
        // A mono call goes to both sides.
        assert_eq!(p[2].links, [(601, 921), (601, 922)]);
        let all: Vec<u64> = p.iter().flat_map(|s| s.links.iter().map(|l| l.0)).collect();
        assert!(!all.contains(&310), "the mic never reaches an app strip");
    }

    #[test]
    fn an_app_that_isnt_running_is_idle_with_nothing_to_link() {
        let p = plan(&dump(), &want(&[("music", "vlc")]));
        assert_eq!(
            p[0],
            AppState {
                source: "music".into(),
                streams: vec![],
                playing: false,
                capture: true,
                links: vec![],
            }
        );
    }

    #[test]
    fn a_paused_app_is_idle_and_playing_again_is_playing() {
        let mut d = dump();
        d[3]["info"]["state"] = "idle".into();
        let p = plan(&d, &want(&[("music", "spotify")]));
        assert!(!p[0].playing && p[0].streams == [40]);
        d[3]["info"]["state"] = "running".into();
        assert!(plan(&d, &want(&[("music", "spotify")]))[0].playing);
    }

    #[test]
    fn a_restarted_app_is_linked_again_under_its_new_node() {
        let w = want(&[("music", "spotify")]);
        let mut d = dump();
        // Linked once…
        d.as_array_mut()
            .unwrap()
            .extend([link_obj(401, 901), link_obj(402, 902)]);
        assert!(plan(&d, &w)[0].links.is_empty());
        // …then Spotify quits: its node, ports and links go.
        d.as_array_mut().unwrap().retain(|o| {
            let id = o["id"].as_u64().unwrap_or_default();
            let port_node = o["info"]["props"]["node.id"].as_u64();
            let link_out = o["info"]["output-port-id"].as_u64();
            id != 40 && port_node != Some(40) && !matches!(link_out, Some(401 | 402))
        });
        let gone = &plan(&d, &w)[0];
        assert!(gone.streams.is_empty() && !gone.playing && gone.links.is_empty());
        // It comes back as node 140.
        d.as_array_mut().unwrap().extend([
            stream(140, "Spotify", "spotify", "running"),
            port(1401, 140, "output", "FL"),
            port(1402, 140, "output", "FR"),
        ]);
        let back = &plan(&d, &w)[0];
        assert_eq!(back.streams, [140]);
        assert_eq!(back.links, [(1401, 901), (1402, 902)]);
    }

    #[test]
    fn no_capture_stream_yet_means_nothing_to_link() {
        let p = plan(&dump(), &want(&[("other", "spotify")]));
        assert!(p[0].playing && !p[0].capture && p[0].links.is_empty());
    }

    #[test]
    fn ports_pair_by_channel() {
        let ch = |v: &[(u64, &str)]| -> Vec<(u64, String)> {
            v.iter().map(|(i, c)| (*i, c.to_string())).collect()
        };
        let stereo = ch(&[(1, "FL"), (2, "FR")]);
        assert_eq!(
            pair(&ch(&[(10, "FL"), (11, "FR")]), &stereo),
            [(10, 1), (11, 2)]
        );
        assert_eq!(pair(&ch(&[(10, "MONO")]), &stereo), [(10, 1), (10, 2)]);
        assert_eq!(
            pair(&ch(&[(10, "FL"), (11, "FR")]), &ch(&[(1, "MONO")])),
            [(10, 1), (11, 1)]
        );
        // 5.1 into stereo: the fronts only.
        assert_eq!(
            pair(
                &ch(&[(10, "FL"), (11, "FR"), (12, "FC"), (13, "LFE")]),
                &stereo
            ),
            [(10, 1), (11, 2)]
        );
        assert!(pair(&ch(&[(10, "FL")]), &[]).is_empty());
    }

    #[test]
    fn capture_nodes_are_named_after_the_source() {
        assert_eq!(capture_node("music"), "castwright-app.music");
        assert_eq!(capture_node("a b\"c"), "castwright-app.a_b_c");
    }

    #[test]
    fn no_pipewire_means_no_apps() {
        assert!(apps(&json!(null)).is_empty());
        let p = plan(&json!(null), &want(&[("music", "spotify")]));
        assert!(!p[0].playing && !p[0].capture);
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The OBS importer against a collection shaped like the BENCH one (names and paths made up).

use castwright_core::config::Config;
use castwright_core::import_obs::{Probe, import};
use castwright_core::model::{
    Anchor, AudioPolicy, Canvas, Crop, Filter, Fit, Id, SourceKind, Transform, V4l2Format,
};
use serde_json::{Value, json};

struct FakeProbe;

impl Probe for FakeProbe {
    fn video_size(&self, kind: &SourceKind) -> Option<(u32, u32)> {
        match kind {
            SourceKind::V4l2 { device, .. } if device == "/dev/video10" => Some((1280, 720)),
            SourceKind::Image { .. } => Some((512, 512)),
            _ => None,
        }
    }

    fn stable_device(&self, device: &str) -> Option<String> {
        (device == "/dev/video0").then(|| "/dev/v4l/by-id/usb-Cam-video-index0".into())
    }
}

const SECRET: &str = "s3cr3t-token";

fn item(name: &str, extra: Value) -> Value {
    let mut v = json!({
        "name": name, "visible": true, "rot": 0.0, "align": 5,
        "bounds_type": 0, "bounds_align": 0, "bounds": {"x": 0.0, "y": 0.0},
        "crop_left": 0, "crop_top": 0, "crop_right": 0, "crop_bottom": 0,
        "pos": {"x": 0.0, "y": 0.0}, "scale": {"x": 1.0, "y": 1.0}
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}

fn collection() -> Value {
    json!({
        "name": "Bench",
        "current_program_scene": "Scope Camera",
        "scene_order": [
            {"name": "Starting Soon"}, {"name": "Overhead Camera"},
            {"name": "Scope Camera"}, {"name": "Terminal"}, {"name": "Overhead Background"}
        ],
        "groups": [],
        "DesktopAudioDevice1": {"id": "pulse_output_capture", "name": "Desktop Audio"},
        "sources": [
            {"id": "v4l2_input", "name": "PIXY", "muted": false, "volume": 1.0,
             "settings": {"device_id": "/dev/video0", "pixelformat": 1196444237u64,
                          "resolution": (1280u64 << 32) | 720},
             "filters": [{"id": "mask_filter", "name": "Rounded", "enabled": true,
                          "settings": {"image_path": "/srv/mask.png", "type": "mask_alpha_filter.effect"}}]},
            {"id": "v4l2_input", "name": "BenchHud", "muted": false, "volume": 1.0,
             "settings": {"device_id": "/dev/video10", "pixelformat": 861030210u64}},
            {"id": "ffmpeg_source", "name": "Mevo SRT", "muted": true, "volume": 0.0,
             "settings": {"is_local_file": false, "input": "udp://127.0.0.1:4202?timeout=15000000&overrun_nonfatal=1"}},
            {"id": "browser_source", "name": "HUD Meter", "muted": false, "volume": 1.0,
             "settings": {"url": format!("http://127.0.0.1:8080/meter?token={SECRET}"),
                          "width": 400, "height": 200, "css": "body { opacity: 0.8; }"}},
            {"id": "browser_source", "name": "Alerts", "muted": true, "volume": 1.0,
             "settings": {"url": format!("https://alerts.example/{SECRET}#k"), "width": 1920, "height": 1080,
                          "reroute_audio": true}},
            {"id": "browser_source", "name": "Intro Screen", "muted": false, "volume": 1.0,
             "settings": {"is_local_file": true, "local_file": "/srv/intro.html", "width": 1920, "height": 1080}},
            {"id": "image_source", "name": "Logo", "muted": false, "volume": 1.0,
             "settings": {"file": "/srv/logo.png"}},
            {"id": "pulse_input_capture", "name": "Mic", "muted": false, "volume": 1.0,
             "settings": {"device_id": "alsa_input.usb-Mic.analog-stereo"}},
            {"id": "ffmpeg_source", "name": "Stream Music", "muted": false, "volume": 0.3,
             "settings": {"is_local_file": true, "local_file": "/srv/music.wav", "looping": true}},
            {"id": "pipewire-screen-capture-source", "name": "Terminal Window", "muted": false, "volume": 1.0,
             "settings": {"RestoreToken": "not-reusable"}},
            {"id": "text_ft2_source_v2", "name": "Caption", "muted": false, "volume": 1.0, "settings": {}},
            {"id": "scene", "name": "Overhead Background", "settings": {"items": [
                item("Mevo SRT", json!({"rot": 180.0, "pos": {"x": 1920.0, "y": 1080.0}}))
             ]},
             "filters": [{"id": "color_filter", "name": "Dim", "enabled": true,
                          "settings": {"color_multiply": 4288256409u64}}]},
            {"id": "scene", "name": "Overhead Camera", "settings": {"items": [
                item("Mevo SRT", json!({"rot": 180.0, "pos": {"x": 1920.0, "y": 1080.0}})),
                item("PIXY", json!({"pos": {"x": 1380.0, "y": 640.0}, "scale": {"x": 0.375, "y": 0.375}})),
                item("Caption", json!({}))
             ]}},
            {"id": "scene", "name": "Scope Camera", "settings": {"items": [
                item("BenchHud", json!({"scale": {"x": 1.5, "y": 1.5}})),
                item("HUD Meter", json!({"align": 6, "pos": {"x": 1920.0, "y": 0.0}})),
                item("Alerts", json!({"crop_right": 1187, "crop_bottom": 463, "scale": {"x": 0.7, "y": 0.7}})),
                item("Logo", json!({"visible": false, "locked": true, "pos": {"x": 40.0, "y": 40.0}, "scale": {"x": 0.25, "y": 0.25}}))
             ]}},
            {"id": "scene", "name": "Terminal", "settings": {"items": [
                item("Overhead Background", json!({})),
                item("Terminal Window", json!({"bounds_type": 2, "bounds_align": 5,
                    "bounds": {"x": 1050.0, "y": 895.0}, "pos": {"x": 870.0, "y": 185.0}, "crop_top": 35}))
             ]}},
            {"id": "scene", "name": "Starting Soon", "settings": {"items": [
                item("Intro Screen", json!({})),
                item("Stream Music", json!({})),
                item("Mic", json!({}))
             ]}}
        ]
    })
}

fn canvas() -> Canvas {
    Canvas {
        width: 1920,
        height: 1080,
        fps: 30,
        ..Canvas::default()
    }
}

fn tf(x: f32, y: f32, width: f32, height: f32) -> Transform {
    Transform {
        x,
        y,
        width,
        height,
        fit: Fit::Stretch,
        anchor: Anchor::Center,
    }
}

#[test]
fn bench_collection_imports_valid_and_round_trips() {
    let out = import(&collection(), canvas(), &FakeProbe);
    let c = &out.config;
    assert_eq!(c.validate(), vec![], "notes: {:#?}", out.notes);
    let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(&back, c);
    let ids: Vec<_> = c.scenes.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "starting-soon",
            "overhead-camera",
            "scope-camera",
            "terminal",
            "overhead-background"
        ],
        "OBS's scene order"
    );
    assert_eq!(c.program_scene, Some(Id::new("scope-camera")));
    assert_eq!(c.canvas.fps, 30);
}

#[test]
fn sources_map_to_their_castwright_kinds() {
    let c = import(&collection(), canvas(), &FakeProbe).config;
    let kind = |id: &str| &c.source(&Id::new(id)).unwrap().kind;
    assert_eq!(
        kind("pixy"),
        &SourceKind::V4l2 {
            device: "/dev/v4l/by-id/usb-Cam-video-index0".into(),
            format: Some(V4l2Format::Mjpeg),
            width: Some(1280),
            height: Some(720),
            fps: None
        }
    );
    assert!(matches!(
        kind("benchhud"),
        SourceKind::V4l2 {
            format: Some(V4l2Format::Raw),
            width: None,
            ..
        }
    ));
    assert!(
        matches!(kind("mevo-srt"), SourceKind::Srt { uri, .. } if uri == "udp://127.0.0.1:4202"),
        "ffmpeg's udp options are dropped"
    );
    assert_eq!(
        c.source(&Id::new("mevo-srt")).unwrap().audio,
        AudioPolicy::Drop,
        "muted in OBS"
    );
    assert!(
        matches!(kind("intro-screen"), SourceKind::Browser { url, .. } if url == "file:///srv/intro.html")
    );
    assert_eq!(
        c.source(&Id::new("hud-meter")).unwrap().audio,
        AudioPolicy::Drop,
        "browser audio not rerouted into OBS"
    );
    assert!(
        matches!(kind("mic"), SourceKind::PipewireAudio { node } if node == "alsa_input.usb-Mic.analog-stereo")
    );
    assert!(matches!(
        kind("stream-music"),
        SourceKind::Media { looping: true, .. }
    ));
    let vol = |id: &str| c.source(&Id::new(id)).unwrap().volume;
    assert!(
        (vol("stream-music") - 0.3).abs() < 1e-9,
        "OBS fader carried over"
    );
    assert_eq!(vol("mic"), 1.0);
    assert!(
        matches!(kind("terminal-window"), SourceKind::WindowCapture { title_hint: Some(h) } if h == "Terminal")
    );
    assert!(
        c.source(&Id::new("caption")).is_none(),
        "text isn't supported"
    );
}

#[test]
fn transforms_match_obs_placement() {
    let c = import(&collection(), canvas(), &FakeProbe).config;
    let scene = |id: &str| c.scene(&Id::new(id)).unwrap();

    let overhead = &scene("overhead-camera").items;
    assert_eq!(overhead[0].transform, Some(tf(0.0, 0.0, 1920.0, 1080.0)));
    assert_eq!(overhead[0].rotation, 180, "the upside-down Mevo");
    assert_eq!(overhead[1].transform, Some(tf(1380.0, 640.0, 480.0, 270.0)));
    assert!(
        matches!(&overhead[1].filters[..], [Filter::ImageMask { path }] if path.to_str() == Some("/srv/mask.png"))
    );
    assert_eq!(overhead.len(), 2, "the caption item is left out");

    let scope = &scene("scope-camera").items;
    assert_eq!(
        scope[0].transform,
        Some(tf(0.0, 0.0, 1920.0, 1080.0)),
        "probed 1280×720 at 1.5×"
    );
    assert_eq!(
        scope[1].transform,
        Some(tf(1520.0, 0.0, 400.0, 200.0)),
        "top-right aligned"
    );
    assert_eq!(scope[1].alpha, 0.8, "the page's CSS opacity");
    assert_eq!(
        scope[2].crop,
        Crop {
            left: 0,
            top: 0,
            right: 1187,
            bottom: 463
        }
    );
    let alerts = scope[2].transform.as_ref().unwrap();
    assert!(
        (alerts.width - 733_f32 * 0.7).abs() < 0.01 && (alerts.height - 617_f32 * 0.7).abs() < 0.01,
        "{alerts:?}"
    );
    assert!(!scope[3].visible, "hidden items stay hidden");
    assert!(scope[3].locked, "OBS's lock carries over to the editor");
    assert!(!scope[2].locked);

    let terminal = &scene("terminal").items;
    assert_eq!(terminal[0].scene, Some(Id::new("overhead-background")));
    let window = terminal[1].transform.as_ref().unwrap();
    assert_eq!(
        (
            window.x,
            window.y,
            window.width,
            window.height,
            window.fit,
            window.anchor
        ),
        (870.0, 185.0, 1050.0, 895.0, Fit::Contain, Anchor::TopLeft)
    );
    assert_eq!(terminal[1].crop.top, 35);
}

#[test]
fn scene_filters_go_to_their_items() {
    let c = import(&collection(), canvas(), &FakeProbe).config;
    let bg = c.scene(&Id::new("overhead-background")).unwrap();
    assert!(matches!(
        &bg.items[0].filters[..],
        [Filter::Color { multiply: Some(m), opacity, .. }] if m == "#999999" && *opacity == 1.0
    ));
}

#[test]
fn notes_cover_the_gaps_without_leaking_urls() {
    let notes = import(&collection(), canvas(), &FakeProbe).notes;
    let all = notes.join("\n");
    assert!(!all.contains(SECRET), "{all}");
    assert!(!all.contains("http"), "no URLs at all: {all}");
    for expect in [
        "`Caption`",
        "`PIXY`: /dev/video0 imported as /dev/v4l/by-id/usb-Cam-video-index0",
        "`HUD Meter`: OBS's custom CSS",
        "`Terminal Window`: window capture",
        "`Mevo SRT`: network stream",
        "`Mevo SRT`: no known picture size",
        "DesktopAudioDevice1",
    ] {
        assert!(all.contains(expect), "missing {expect:?} in:\n{all}");
    }
}

#[test]
fn chroma_key_sharpen_and_lut_filters_import_with_obs_scales() {
    let mut obs = collection();
    let mevo = obs["sources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["name"] == "Mevo SRT")
        .unwrap();
    mevo["filters"] = json!([
        {"id": "chroma_key_filter_v2", "name": "Key", "enabled": true,
         "settings": {"key_color_type": "custom", "key_color": 0x0000FF00u64 | 0xFF000000u64 | 0x40,
                      "similarity": 250, "smoothness": 40}},
        {"id": "sharpness_filter_v2", "name": "Sharp", "enabled": true, "settings": {"sharpness": 0.2}},
        {"id": "clut_filter", "name": "Look", "enabled": true,
         "settings": {"image_path": "/srv/look.cube", "clut_amount": 0.5}},
        {"id": "chroma_key_filter_v2", "name": "Off", "enabled": false, "settings": {}}
    ]);
    let c = import(&obs, canvas(), &FakeProbe).config;
    let filters: Vec<&Filter> = c
        .scenes
        .iter()
        .flat_map(|s| &s.items)
        .filter(|i| i.source == Some(Id::new("mevo-srt")))
        .flat_map(|i| &i.filters)
        .collect();
    assert!(!filters.is_empty(), "the Mevo is placed somewhere");
    assert_eq!(
        filters[..3],
        [
            &Filter::ChromaKey {
                color: "#40ff00".into(),
                similarity: 0.25,
                smoothness: 0.04,
                spill: 0.1,
            },
            &Filter::Sharpen { amount: 0.2 },
            &Filter::Lut {
                path: "/srv/look.cube".into(),
                amount: 0.5,
            },
        ]
    );
}

#[test]
fn every_filter_kind_lists_its_settings() {
    let kinds = Filter::kinds();
    let names: Vec<&str> = kinds.iter().map(|k| k.kind).collect();
    assert_eq!(
        names,
        ["image-mask", "color", "chroma-key", "sharpen", "lut"]
    );
    // Each listed kind's defaults parse back as that filter.
    for k in &kinds {
        let mut t = toml::Table::new();
        t.insert("type".into(), k.kind.into());
        for p in &k.params {
            let v = match (p.kind, &p.default) {
                ("path", _) => toml::Value::from("/srv/x.png"),
                (_, Some(d)) => toml::Value::try_from(d).unwrap(),
                (_, None) => continue,
            };
            t.insert(p.name.into(), v);
        }
        let f: Filter = t.try_into().unwrap_or_else(|e| panic!("{}: {e}", k.kind));
        let back = toml::Value::try_from(&f).unwrap();
        assert_eq!(back["type"].as_str(), Some(k.kind));
    }
}

#[test]
fn every_filter_kind_round_trips_through_obs_settings() {
    use castwright_core::import_obs::{filter_from_obs, filter_label, filter_to_obs};
    use castwright_core::model::Filter;
    use std::path::PathBuf;
    let filters = [
        Filter::ImageMask {
            path: PathBuf::from("/m/round.png"),
        },
        Filter::Color {
            multiply: Some("#999999".into()),
            brightness: 0.25,
            contrast: 1.5,
            saturation: 0.5,
            hue: 30.0,
            opacity: 0.75,
        },
        Filter::Color {
            multiply: None,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            hue: 0.0,
            opacity: 1.0,
        },
        Filter::ChromaKey {
            color: "#2a8fd0".into(),
            similarity: 0.125,
            smoothness: 0.05,
            spill: 0.1,
        },
        Filter::Sharpen { amount: 0.25 },
        Filter::Lut {
            path: PathBuf::from("/l/warm.cube"),
            amount: 0.5,
        },
    ];
    for f in filters {
        let (kind, settings) = filter_to_obs(&f);
        assert_eq!(
            filter_from_obs(kind, &settings),
            Some(f.clone()),
            "{kind} {settings}"
        );
        assert!(!filter_label(&f).is_empty());
    }
    assert_eq!(
        filter_from_obs("scroll_filter", &serde_json::json!({})),
        None
    );
}

#[test]
fn desktop_audio_imports_as_an_output_monitor() {
    let mut col = collection();
    let sources = col["sources"].as_array_mut().unwrap();
    sources.push(
        json!({"id": "pulse_output_capture", "name": "Desktop", "muted": false,
                        "volume": 1.0, "settings": {"device_id": "default"}}),
    );
    sources.push(
        json!({"id": "pulse_output_capture", "name": "Room", "muted": false,
                        "volume": 1.0, "settings": {"device_id": "alsa_output.hdmi"}}),
    );
    sources.push(
        json!({"id": "pulse_output_capture", "name": "Jack", "muted": false,
                        "volume": 1.0, "settings": {"device_id": "alsa_output.jack.monitor"}}),
    );
    let c = import(&col, canvas(), &FakeProbe).config;
    let node = |id: &str| match &c.source(&Id::new(id)).unwrap().kind {
        SourceKind::PipewireAudio { node } => node.clone(),
        k => panic!("{id}: {k:?}"),
    };
    assert_eq!(
        node("desktop"),
        "@DEFAULT_MONITOR@",
        "follows the default output, as OBS does"
    );
    assert_eq!(node("room"), "alsa_output.hdmi.monitor");
    assert_eq!(node("jack"), "alsa_output.jack.monitor");
}

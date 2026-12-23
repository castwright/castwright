// SPDX-License-Identifier: AGPL-3.0-or-later
use castwright_core::model::{AudioPolicy, Filter, Id, ItemTarget, OutputKind, SourceKind};
use castwright_core::{Config, ConfigError, Problem, SCHEMA_VERSION};
use pretty_assertions::assert_eq;

const BENCH: &str = include_str!("fixtures/bench.toml");

fn id(s: &str) -> Id {
    Id::new(s)
}

fn problems(text: &str) -> Vec<Problem> {
    match Config::from_toml(text) {
        Err(ConfigError::Invalid(p)) => p,
        other => panic!("expected validation problems, got {other:?}"),
    }
}

#[test]
fn bench_fixture_loads_and_validates() {
    let c = Config::from_toml(BENCH).unwrap();
    assert_eq!(c.sources.len(), 9);
    assert_eq!(c.scenes.len(), 4);
    assert_eq!(c.encoders.len(), 2);
    assert_eq!(c.outputs.len(), 3);

    let mevo = c.source(&id("mevo")).unwrap();
    assert_eq!(mevo.audio, AudioPolicy::Drop);
    match &mevo.kind {
        SourceKind::Srt {
            latency_ms,
            stall_timeout_s,
            ..
        } => {
            assert_eq!(
                (*latency_ms, *stall_timeout_s),
                (300, 2),
                "SRT defaults apply"
            );
        }
        k => panic!("mevo should be srt, got {k:?}"),
    }
    assert!(matches!(
        c.source(&id("music")).unwrap().kind,
        SourceKind::Media { looping: true, .. }
    ));

    let la = c.scene(&id("logic-analyzer")).unwrap();
    assert_eq!(
        la.items[0].target(),
        Some(ItemTarget::Scene(&id("overhead-bg")))
    );
    assert_eq!(la.items[1].crop.top, 30);
    assert!(!la.items[2].visible);

    let scope = c.scene(&id("scope")).unwrap();
    assert!(matches!(
        scope.items[1].filters[0],
        Filter::ImageMask { .. }
    ));
    assert_eq!(c.scene(&id("starting-soon")).unwrap().items[1].alpha, 0.8);

    let twitch = c.outputs.iter().find(|o| o.id == id("twitch")).unwrap();
    assert!(
        matches!(&twitch.kind, OutputKind::Rtmp { stream_key_ref, .. } if stream_key_ref.starts_with("keyring:"))
    );
}

#[test]
fn round_trip_is_lossless() {
    let first = Config::from_toml(BENCH).unwrap();
    let text = first.to_toml().unwrap();
    let second = Config::from_toml(&text).unwrap();
    assert_eq!(first, second);
}

#[test]
fn the_compositor_is_wgpu_and_gl_is_refused() {
    use castwright_core::config::Problem;
    use castwright_core::model::CompositorKind;
    let c = Config::from_toml(BENCH).unwrap();
    assert_eq!(c.canvas.compositor, CompositorKind::Wgpu);
    assert!(!c.to_toml().unwrap().contains("compositor"));
    assert!(c.validate().is_empty());

    let text = BENCH.replacen("[canvas]\n", "[canvas]\ncompositor = \"gl\"\n", 1);
    match Config::from_toml(&text) {
        Err(castwright_core::config::ConfigError::Invalid(problems)) => {
            assert_eq!(problems, [Problem::RemovedCompositor]);
            assert!(problems[0].to_string().contains("delete the line"));
        }
        other => panic!("expected the GL compositor refused, got {other:?}"),
    }
}

/// duplexchat became chatwright: a scene saved with `plugin://duplexchat/…` loads (and so
/// saves) as `plugin://chatwright/…`.
#[test]
fn renamed_plugin_urls_load_under_the_new_id() {
    let text = BENCH.replace(
        "http://127.0.0.1:8780/panel/meter",
        "plugin://duplexchat/overlay?size=22",
    );
    let c = Config::from_toml(&text).unwrap();
    let urls: Vec<&str> = c
        .sources
        .iter()
        .filter_map(|s| match &s.kind {
            SourceKind::Browser { url, .. } => Some(url.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        urls.contains(&"plugin://chatwright/overlay?size=22"),
        "{urls:?}"
    );
    assert!(!c.to_toml().unwrap().contains("duplexchat"));
}

#[test]
fn unknown_keys_survive_a_round_trip() {
    let c = Config::from_toml(BENCH).unwrap();
    let text = c.to_toml().unwrap();
    assert!(
        text.contains("notes = \"unknown top-level keys survive a round trip\""),
        "{text}"
    );
    assert!(
        text.contains("owner_note = \"unknown item keys survive too\""),
        "{text}"
    );
    let again = Config::from_toml(&text).unwrap();
    assert_eq!(
        again.extra.get("notes").and_then(|v| v.as_str()),
        Some("unknown top-level keys survive a round trip")
    );
}

#[test]
fn source_settings_dont_leak_into_extra() {
    let c = Config::from_toml(BENCH).unwrap();
    for s in &c.sources {
        assert!(
            s.extra.is_empty(),
            "source `{}` put known keys in extra: {:?}",
            s.id,
            s.extra
        );
    }
    for o in &c.outputs {
        assert!(
            o.extra.is_empty(),
            "output `{}` put known keys in extra: {:?}",
            o.id,
            o.extra
        );
    }
}

#[test]
fn encoders_adapt_their_bitrate_unless_told_not_to() {
    let c = Config::from_toml(BENCH).unwrap();
    let stream = &c.encoders[0];
    assert!(stream.adaptive_bitrate, "on by default (#608)");
    assert_eq!(
        stream.min_bitrate_kbps, None,
        "40% of the target, in the engine"
    );
    assert!(stream.extra.is_empty(), "{:?}", stream.extra);
    let text = c.to_toml().unwrap();
    assert!(
        !text.contains("adaptive_bitrate"),
        "the default isn't saved"
    );

    let text = BENCH.replacen(
        "bitrate_kbps = 4500\n",
        "bitrate_kbps = 4500\nadaptive_bitrate = false\nmin_bitrate_kbps = 2500\n",
        1,
    );
    let c = Config::from_toml(&text).unwrap();
    assert!(!c.encoders[0].adaptive_bitrate);
    assert_eq!(c.encoders[0].min_bitrate_kbps, Some(2500));
    assert!(c.encoders[0].extra.is_empty());
    let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(again, c);
}

#[test]
fn a_zero_bitrate_floor_is_refused() {
    let text = BENCH.replacen(
        "bitrate_kbps = 4500\n",
        "bitrate_kbps = 4500\nmin_bitrate_kbps = 0\n",
        1,
    );
    let p = problems(&text);
    assert_eq!(p.len(), 1, "{p:?}");
    assert!(
        p[0].to_string().contains("`min_bitrate_kbps` is 0"),
        "{}",
        p[0]
    );
}

#[test]
fn defaults_are_omitted_when_saving() {
    let text = Config::from_toml(BENCH).unwrap().to_toml().unwrap();
    assert!(!text.contains("visible = true"));
    assert!(!text.contains("alpha = 1.0"));
    assert!(!text.contains("audio = \"use\""));
}

#[test]
fn save_and_load_round_trip_on_disk() {
    // `load` resolves relative paths, so compare against a config resolved the same way.
    let dir = std::env::temp_dir().join(format!("cw-config-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("castwright.toml");
    let mut c = Config::from_toml(BENCH).unwrap();
    c.resolve_paths(&dir);
    c.save(&path).unwrap();
    assert!(
        !path.with_extension("toml.tmp").exists(),
        "temp file cleaned up by the rename"
    );
    assert_eq!(Config::load(&path).unwrap(), c);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn empty_config_is_valid() {
    let c = Config::from_toml("schema_version = 1").unwrap();
    assert_eq!(c.canvas.fps, 60);
    assert_eq!(Config::new().schema_version, SCHEMA_VERSION);
}

#[test]
fn newer_schema_is_refused() {
    let err = Config::from_toml("schema_version = 99").unwrap_err();
    assert!(matches!(
        err,
        ConfigError::UnsupportedVersion { found: 99, .. }
    ));
}

#[test]
fn dangling_references_are_reported() {
    let p = problems(
        r##"schema_version = 1
[[scene]]
id = "a"
name = "A"
  [[scene.items]]
  source = "ghost"
  [[scene.items]]
  scene = "nowhere"
[[encoder]]
id = "e"
codec = "h264"
width = 1280
height = 720
fps = 60
bitrate_kbps = 4500
[[output]]
id = "o"
name = "O"
encoder = "missing"
kind = "recording"
dir = "/rec"
"##,
    );
    assert_eq!(
        p,
        vec![
            Problem::UnknownSource {
                scene: id("a"),
                index: 0,
                source: id("ghost")
            },
            Problem::UnknownScene {
                scene: id("a"),
                index: 1,
                target: id("nowhere")
            },
            Problem::UnknownEncoder {
                output: id("o"),
                encoder: id("missing")
            },
        ]
    );
}

#[test]
fn nested_scene_loops_are_reported() {
    let p = problems(
        r##"schema_version = 1
[[scene]]
id = "a"
name = "A"
  [[scene.items]]
  scene = "b"
[[scene]]
id = "b"
name = "B"
  [[scene.items]]
  scene = "a"
"##,
    );
    assert_eq!(
        p,
        vec![Problem::SceneCycle {
            path: vec![id("a"), id("b"), id("a")]
        }]
    );
}

#[test]
fn self_nesting_is_a_loop() {
    let p = problems(
        "schema_version = 1\n[[scene]]\nid = \"a\"\nname = \"A\"\n  [[scene.items]]\n  scene = \"a\"\n",
    );
    assert_eq!(
        p,
        vec![Problem::SceneCycle {
            path: vec![id("a"), id("a")]
        }]
    );
}

#[test]
fn item_must_name_exactly_one_target() {
    let p = problems(
        r##"schema_version = 1
[[source]]
id = "s"
name = "S"
kind = "color"
color = "#000000"
[[scene]]
id = "a"
name = "A"
  [[scene.items]]
  source = "s"
  scene = "a"
  [[scene.items]]
  alpha = 0.5
"##,
    );
    assert_eq!(
        p,
        vec![
            Problem::ItemTarget {
                scene: id("a"),
                index: 0
            },
            Problem::ItemTarget {
                scene: id("a"),
                index: 1
            }
        ]
    );
}

#[test]
fn duplicate_ids_bad_alpha_and_zero_sizes_are_all_reported() {
    let p = problems(
        r##"schema_version = 1
[canvas]
width = 0
height = 1080
fps = 60
[[source]]
id = "s"
name = "S"
kind = "color"
color = "#000000"
[[source]]
id = "s"
name = "S again"
kind = "color"
color = "#ffffff"
[[scene]]
id = "a"
name = "A"
  [[scene.items]]
  source = "s"
  alpha = 1.5
"##,
    );
    assert_eq!(
        p,
        vec![
            Problem::DuplicateId {
                kind: "source",
                id: id("s")
            },
            Problem::ZeroSize {
                what: "the canvas".into()
            },
            Problem::Alpha {
                scene: id("a"),
                index: 0,
                alpha: 1.5
            },
        ]
    );
}

const YT_OUTPUT: &str = r##"schema_version = 1
[[encoder]]
id = "e"
codec = "h264"
width = 1920
height = 1080
fps = 30
bitrate_kbps = 6000
[[output]]
id = "yt"
name = "YouTube"
encoder = "e"
kind = "rtmp"
url = "rtmps://a.rtmps.youtube.com/live2"
stream_key_ref = "keyring:castwright/youtube"
[output.youtube]
"##;

#[test]
fn youtube_latency_defaults_to_ultra_low_and_takes_the_three_names() {
    use castwright_core::model::YouTubeLatency;
    let latency = |line: &str| {
        let c = Config::from_toml(&format!("{YT_OUTPUT}{line}\n")).unwrap();
        let yt = c.outputs[0].youtube.clone().expect("[output.youtube]");
        (yt.latency(), yt.latency.clone())
    };
    assert_eq!(latency(""), (YouTubeLatency::UltraLow, None));
    assert_eq!(latency(r#"latency = "normal""#).0, YouTubeLatency::Normal);
    assert_eq!(latency(r#"latency = "low""#).0, YouTubeLatency::Low);
    let (l, raw) = latency(r#"latency = "ultra-low""#);
    assert_eq!(l, YouTubeLatency::UltraLow);
    assert_eq!(l.api_value(), "ultraLow");

    // It round-trips, and an unset one stays unset.
    let c = Config::from_toml(&format!("{YT_OUTPUT}latency = \"low\"\n")).unwrap();
    let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(
        again.outputs[0]
            .youtube
            .as_ref()
            .unwrap()
            .latency
            .as_deref(),
        Some("low")
    );
    assert_eq!(raw.as_deref(), Some("ultra-low"));
    let plain = Config::from_toml(YT_OUTPUT).unwrap().to_toml().unwrap();
    assert!(!plain.contains("latency"), "{plain}");
}

#[test]
fn a_bad_youtube_latency_is_a_problem() {
    let text = format!("{YT_OUTPUT}latency = \"ultraLow\"\n");
    assert_eq!(
        problems(&text),
        [Problem::YouTubeLatency {
            output: id("yt"),
            latency: "ultraLow".into()
        }]
    );
    assert_eq!(
        Config::from_toml(&text).unwrap_err().to_string(),
        "config has 1 problem(s):\n  - output `yt` has YouTube latency `ultraLow`; use `normal`, `low`, `ultra-low`"
    );
}

#[test]
fn problems_read_as_plain_english() {
    let err = Config::from_toml("schema_version = 1\n[[scene]]\nid = \"a\"\nname = \"A\"\n  [[scene.items]]\n  source = \"ghost\"\n")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "config has 1 problem(s):\n  - scene `a` item 0 uses unknown source `ghost`"
    );
}

#[test]
fn bad_colours_are_reported() {
    let p = problems(
        "schema_version = 1\n[[source]]\nid = \"bg\"\nname = \"BG\"\nkind = \"color\"\ncolor = \"red\"\n",
    );
    assert_eq!(
        p,
        vec![Problem::BadColor {
            source: id("bg"),
            color: "red".into()
        }]
    );
}

#[test]
fn load_resolves_relative_paths_against_the_config_folder() {
    let dir = std::env::temp_dir().join(format!("cw-paths-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("castwright.toml");
    std::fs::write(&path, BENCH).unwrap();
    let c = Config::load(&path).unwrap();
    match &c.source(&id("music")).unwrap().kind {
        SourceKind::Media { path, .. } => assert_eq!(path, &dir.join("music/chill.wav")),
        k => panic!("{k:?}"),
    }
    match &c.scene(&id("scope")).unwrap().items[1].filters[0] {
        Filter::ImageMask { path } => assert_eq!(path, &dir.join("masks/rounded.png")),
        f => panic!("{f:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn layers_flatten_nested_scenes_and_skip_audio_and_hidden() {
    let c = Config::from_toml(BENCH).unwrap();
    assert_eq!(
        c.starting_scene().unwrap().id,
        id("scope"),
        "first scene by default"
    );
    let ids = |scene: &str| {
        c.layers(&id(scene))
            .iter()
            .map(|l| l.source.id.as_str().to_string())
            .collect::<Vec<_>>()
    };
    // scope: benchhud, pixy, hud-meter, logo, (mic is audio), alerts
    assert_eq!(
        ids("scope"),
        ["benchhud", "pixy", "hud-meter", "logo", "alerts"]
    );
    // logic-analyzer nests overhead-bg (mevo) first; hud-meter is hidden
    assert_eq!(ids("logic-analyzer"), ["mevo", "pulseview"]);
    // starting-soon: music is audio-only
    assert_eq!(ids("starting-soon"), ["logo"]);
}

#[test]
fn all_layers_keep_the_scenes_own_hidden_items_to_show_later() {
    let c = Config::from_toml(BENCH).unwrap();
    let layers: Vec<_> = c
        .all_layers(&id("logic-analyzer"))
        .iter()
        .map(|l| (l.source.id.as_str().to_string(), l.top_item, l.shown))
        .collect();
    // Item 0 is the nested overhead-bg scene (its mevo); item 2, hud-meter, is hidden.
    assert_eq!(
        layers,
        [
            ("mevo".to_string(), 0, true),
            ("pulseview".to_string(), 1, true),
            ("hud-meter".to_string(), 2, false),
        ]
    );
    assert!(
        c.layers(&id("logic-analyzer")).iter().all(|l| l.shown),
        "layers() still leaves hidden items out"
    );
}

#[test]
fn program_scene_must_exist() {
    let p = problems("schema_version = 1\nprogram_scene = \"nope\"\n");
    assert_eq!(p, vec![Problem::UnknownProgramScene { scene: id("nope") }]);
}

#[test]
fn parse_errors_never_echo_the_config() {
    let secret = "https://alerts.example/s3cr3t-token";
    let text = format!(
        "schema_version = 1\n[[source]]\nid = \"a\"\nname = \"A\"\nkind = \"browser\"\nurl = \"{secret}\"\nwidth = 1\nheight = 1\nid = \"dup\"\n"
    );
    let err = Config::from_toml(&text).unwrap_err();
    for shown in [format!("{err}"), format!("{err:?}")] {
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }
    assert!(format!("{err}").contains("line 9"), "{err}");
}

#[test]
fn browser_activity_follows_the_scenes_on_program() {
    let c = Config::from_toml(BENCH).unwrap();
    let act = |scenes: &[&str]| {
        let ids: Vec<Id> = scenes.iter().map(|s| id(s)).collect();
        c.browser_activity(&ids)
            .into_iter()
            .map(|(s, on)| (s.as_str().to_string(), on))
            .collect::<Vec<_>>()
    };
    let pages = |a: bool, b: bool| vec![("hud-meter".to_string(), a), ("alerts".to_string(), b)];
    assert_eq!(act(&["scope"]), pages(true, true));
    // logic-analyzer hides the meter and has no alerts
    assert_eq!(act(&["logic-analyzer"]), pages(false, false));
    // mid-fade both scenes count
    assert_eq!(act(&["logic-analyzer", "scope"]), pages(true, true));
}

#[test]
fn a_page_that_asks_reloads_when_its_scene_goes_on_program() {
    let mut c = Config::from_toml(BENCH).unwrap();
    for s in &mut c.sources {
        if let castwright_core::model::SourceKind::Browser {
            reload_when_active, ..
        } = &mut s.kind
        {
            *reload_when_active = s.id.as_str() == "alerts";
        }
    }
    let act = |scenes: &[&str]| {
        let ids: Vec<Id> = scenes.iter().map(|s| id(s)).collect();
        c.browser_activity(&ids)
            .into_iter()
            .map(|(s, on)| (s.clone(), on))
            .collect::<Vec<_>>()
    };
    let reloads = |before: &[&str], now: &[&str]| {
        let (b, n) = (act(before), act(now));
        let b: Vec<(&Id, bool)> = b.iter().map(|(s, on)| (s, *on)).collect();
        let n: Vec<(&Id, bool)> = n.iter().map(|(s, on)| (s, *on)).collect();
        c.browser_reloads(&b, &n)
            .into_iter()
            .map(|s| s.as_str().to_string())
            .collect::<Vec<_>>()
    };
    // logic-analyzer has no alerts; scope has them: cutting in reloads the page that asks,
    // and only it (the meter comes on too but didn't ask).
    assert_eq!(reloads(&["logic-analyzer"], &["scope"]), vec!["alerts"]);
    // Staying on program, or going off, reloads nothing.
    assert!(reloads(&["scope"], &["scope"]).is_empty());
    assert!(reloads(&["scope"], &["logic-analyzer"]).is_empty());
    // Mid-fade the page was already on program, so the end of the fade doesn't reload it.
    assert!(reloads(&["logic-analyzer", "scope"], &["scope"]).is_empty());
    // The engine's first look has nothing before it: the page has only just loaded.
    let n = act(&["scope"]);
    let n: Vec<(&Id, bool)> = n.iter().map(|(s, on)| (s, *on)).collect();
    assert!(c.browser_reloads(&[], &n).is_empty());
}

#[test]
fn audio_is_heard_only_in_scenes_that_place_it() {
    let c = Config::from_toml(BENCH).unwrap();
    let heard = |scenes: &[&str]| {
        let ids: Vec<Id> = scenes.iter().map(|s| id(s)).collect();
        c.audio_activity(&ids)
            .into_iter()
            .filter(|(s, _)| ["mic", "music"].contains(&s.as_str()))
            .map(|(s, on)| (s.as_str().to_string(), on))
            .collect::<Vec<_>>()
    };
    let pair =
        |mic: bool, music: bool| vec![("mic".to_string(), mic), ("music".to_string(), music)];
    assert_eq!(heard(&["scope"]), pair(true, false));
    assert_eq!(heard(&["starting-soon"]), pair(false, true));
    // mid-fade both scenes count
    assert_eq!(heard(&["starting-soon", "scope"]), pair(true, true));
}

#[test]
fn a_source_in_no_scene_is_always_heard() {
    let mut c = Config::from_toml(BENCH).unwrap();
    for scene in &mut c.scenes {
        scene.items.retain(|i| !matches!(i.target(), Some(castwright_core::model::ItemTarget::Source(s)) if s.as_str() == "mic"));
    }
    let on = c
        .audio_activity(&[id("starting-soon")])
        .into_iter()
        .find(|(s, _)| s.as_str() == "mic")
        .map(|(_, on)| on);
    assert_eq!(on, Some(true));
}

#[test]
fn source_volume_round_trips_and_defaults_to_unity() {
    let c = Config::from_toml(BENCH).unwrap();
    assert_eq!(c.source(&id("mic")).unwrap().volume, 1.0);
    let mut c2 = c.clone();
    c2.sources
        .iter_mut()
        .find(|s| s.id.as_str() == "music")
        .unwrap()
        .volume = 0.305;
    let text = c2.to_toml().unwrap();
    assert!(text.contains("volume = 0.305"), "{text}");
    assert!(
        !text.contains("volume = 1.0"),
        "unity isn't written: {text}"
    );
    let back = Config::from_toml(&text).unwrap();
    assert_eq!(back.source(&id("music")).unwrap().volume, 0.305);
}

#[test]
fn items_toggled_while_running_decide_audio_and_page_rate() {
    use castwright_core::model::ItemTarget;
    let c = Config::from_toml(BENCH).unwrap();
    // Item index of `source` among the scene's own items.
    let index = |scene: &str, source: &str| {
        c.scene(&id(scene))
            .unwrap()
            .items
            .iter()
            .position(|i| matches!(i.target(), Some(ItemTarget::Source(s)) if s.as_str() == source))
            .unwrap()
    };
    let on = |list: Vec<(&Id, bool)>, source: &str| {
        list.into_iter()
            .find(|(s, _)| s.as_str() == source)
            .map(|(_, on)| on)
            .unwrap()
    };
    let (mic, meter) = (index("scope", "mic"), index("scope", "hud-meter"));
    let hide = move |scene: &Id, i: usize| {
        (scene.as_str() == "scope" && (i == mic || i == meter)).then_some(false)
    };
    let scope = [id("scope")];
    assert!(on(c.audio_activity(&scope), "mic"));
    assert!(
        !on(c.audio_activity_with(&scope, &hide), "mic"),
        "hidden: not heard"
    );
    assert!(on(c.browser_activity(&scope), "hud-meter"));
    assert!(
        !on(c.browser_activity_with(&scope, &hide), "hud-meter"),
        "hidden: repaints slowly"
    );
    // Another scene's toggles don't touch this one.
    let other = |scene: &Id, _: usize| (scene.as_str() == "logic-analyzer").then_some(false);
    assert!(on(c.audio_activity_with(&scope, &other), "mic"));

    // logic-analyzer hides the meter in the config; showing it while running counts.
    let la_meter = index("logic-analyzer", "hud-meter");
    let show = move |scene: &Id, i: usize| {
        (scene.as_str() == "logic-analyzer" && i == la_meter).then_some(true)
    };
    let la = [id("logic-analyzer")];
    assert!(!on(c.browser_activity(&la), "hud-meter"));
    assert!(on(c.browser_activity_with(&la, &show), "hud-meter"));
}

fn rtsp(lines: &str) -> String {
    format!(
        "schema_version = 1\n[[source]]\nid = \"cam\"\nname = \"Overhead\"\nkind = \"rtsp\"\n{lines}\n"
    )
}

#[test]
fn an_rtsp_camera_defaults_to_tcp_a_low_latency_and_auto_codec() {
    use castwright_core::model::{DEFAULT_RTSP_LATENCY_MS, RtspCodec, RtspTransport};
    let c = Config::from_toml(&rtsp(
        "uri = \"rtsp://192.0.2.64:554/Streaming/Channels/101\"",
    ))
    .unwrap();
    assert_eq!(
        c.source(&id("cam")).unwrap().kind,
        SourceKind::Rtsp {
            uri: "rtsp://192.0.2.64:554/Streaming/Channels/101".into(),
            credentials_ref: None,
            transport: RtspTransport::Tcp,
            latency_ms: DEFAULT_RTSP_LATENCY_MS,
            codec: RtspCodec::Auto,
            stall_timeout_s: 2,
        }
    );
    const { assert!(DEFAULT_RTSP_LATENCY_MS <= 200) };

    let c = Config::from_toml(&rtsp(
        "uri = \"rtsp://cam.lan/h264\"\ncredentials_ref = \"keyring:castwright/overhead\"\n\
         transport = \"udp\"\nlatency_ms = 80\ncodec = \"hevc\"\nstall_timeout_s = 4\naudio = \"drop\"",
    ))
    .unwrap();
    let s = c.source(&id("cam")).unwrap();
    assert_eq!(s.audio, AudioPolicy::Drop);
    let SourceKind::Rtsp {
        credentials_ref,
        transport,
        latency_ms,
        codec,
        stall_timeout_s,
        ..
    } = &s.kind
    else {
        panic!("{:?}", s.kind)
    };
    assert_eq!(
        (
            credentials_ref.as_deref(),
            *transport,
            *latency_ms,
            *codec,
            *stall_timeout_s
        ),
        (
            Some("keyring:castwright/overhead"),
            RtspTransport::Udp,
            80,
            RtspCodec::Hevc,
            4
        )
    );
    // It round-trips, with no unknown keys left over.
    let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(again.source(&id("cam")), c.source(&id("cam")));
    assert!(again.source(&id("cam")).unwrap().extra.is_empty());
    assert!(
        s.kind.controls().is_none(),
        "an RTSP camera has no controls"
    );
}

#[test]
fn an_rtsp_uri_with_a_login_in_it_is_refused_without_quoting_it() {
    let text = rtsp("uri = \"rtsp://admin:hunter2-secret@192.0.2.64:554/Streaming/Channels/101\"");
    let p = problems(&text);
    assert!(
        matches!(&p[..], [Problem::Rtsp { source, .. }] if source == &id("cam")),
        "{p:?}"
    );
    let err = Config::from_toml(&text).unwrap_err().to_string();
    assert!(
        err.contains("source `cam`: its uri has a login in it"),
        "{err}"
    );
    assert!(err.contains("credentials_ref"), "{err}");
    assert!(
        !err.contains("hunter2") && !format!("{p:?}").contains("hunter2"),
        "the password never reaches a message: {err}"
    );
}

#[test]
fn bad_rtsp_settings_are_problems() {
    let why = |lines: &str| match &problems(&rtsp(lines))[..] {
        [Problem::Rtsp { why, .. }] => why.clone(),
        p => panic!("{p:?}"),
    };
    assert_eq!(
        why("uri = \"http://192.0.2.64/video\""),
        "its uri isn't an rtsp:// or rtsps:// address"
    );
    assert_eq!(why("uri = \"rtsp:///path\""), "its uri has no host");
    assert_eq!(
        why("uri = \"rtsp://h/p\"\ncredentials_ref = \"admin:pw\""),
        "its credentials_ref `admin:pw` isn't a keyring:<service>/<account> or env:<VAR> reference"
    );
    // MJPEG isn't a codec it takes: that's a parse error, not a problem.
    assert!(Config::from_toml(&rtsp("uri = \"rtsp://h/p\"\ncodec = \"mjpeg\"")).is_err());
    assert!(
        Config::from_toml(&rtsp(
            "uri = \"rtsps://h/p\"\ncredentials_ref = \"env:CAM_LOGIN\""
        ))
        .is_ok()
    );
}

#[test]
fn a_camera_login_splits_into_user_and_password() {
    use castwright_core::model::split_login;
    assert_eq!(
        split_login("admin:pa:ss\n"),
        Ok(("admin".into(), "pa:ss".into()))
    );
    let e = split_login("hunter2-no-colon").unwrap_err();
    assert!(!e.contains("hunter2"), "{e}");
    assert!(split_login(":pw").is_err());
}

/// What the API sends for a camera (the config, as JSON) holds the login's reference and
/// nothing resolved from it: the engine never puts the login in the config.
#[test]
fn an_rtsp_camera_as_the_api_sends_it_holds_only_the_logins_reference() {
    let c = Config::from_toml(&rtsp(
        "uri = \"rtsp://192.0.2.64/x\"\ncredentials_ref = \"keyring:castwright/overhead\"",
    ))
    .unwrap();
    let v = serde_json::to_value(c.source(&id("cam")).unwrap()).unwrap();
    let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "codec",
            "credentials_ref",
            "id",
            "kind",
            "latency_ms",
            "name",
            "stall_timeout_s",
            "transport",
            "uri"
        ]
    );
    assert_eq!(v["credentials_ref"], "keyring:castwright/overhead");
}

const DELAYED: &str = r#"schema_version = 1

[[source]]
id = "pixy"
name = "PIXY"
kind = "test-pattern"
video_delay_ms = DELAY

[[scene]]
id = "main"
name = "Main"
  [[scene.items]]
  source = "pixy"
"#;

#[test]
fn a_video_delay_reads_stays_out_of_extra_and_round_trips() {
    let c = castwright_core::Config::from_toml(&DELAYED.replace("DELAY", "130")).unwrap();
    let s = c.source(&castwright_core::model::Id::new("pixy")).unwrap();
    assert_eq!(s.video_delay_ms, 130);
    assert!(s.extra.is_empty(), "{:?}", s.extra);
    let again = castwright_core::Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(again, c);
    // Unset isn't written out.
    let plain =
        castwright_core::Config::from_toml(&DELAYED.replace("video_delay_ms = DELAY\n", ""))
            .unwrap();
    assert!(!plain.to_toml().unwrap().contains("video_delay_ms"));
}

#[test]
fn a_video_delay_past_the_cap_is_refused() {
    let max = castwright_core::config::MAX_VIDEO_DELAY_MS;
    assert!(
        castwright_core::Config::from_toml(&DELAYED.replace("DELAY", &max.to_string())).is_ok()
    );
    match castwright_core::Config::from_toml(&DELAYED.replace("DELAY", &(max + 1).to_string())) {
        Err(castwright_core::ConfigError::Invalid(p)) => assert_eq!(
            p.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec![format!(
                "source `pixy` has video_delay_ms {}; it must be 0–{max}",
                max + 1
            )]
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_guest_send_checks_its_strips_and_refuses_to_capture_itself() {
    let p = problems(
        r#"schema_version = 1
[[source]]
id = "mic"
name = "Mic"
kind = "pipewire-audio"
node = "alsa_input.usb-mic"

[[source]]
id = "loop"
name = "Loop"
kind = "pipewire-audio"
node = "castwright-guest"

[audio.guest]
sends = { mic = "post", discord = "post" }
"#,
    );
    let words: Vec<_> = p.iter().map(|p| p.to_string()).collect();
    assert_eq!(words.len(), 2, "{words:?}");
    assert!(
        words.iter().any(|w| w.contains("no source `discord`")),
        "{words:?}"
    );
    assert!(
        words
            .iter()
            .any(|w| w.contains("`loop` captures the guest send")),
        "{words:?}"
    );
}

#[test]
fn no_source_can_take_the_meters_mix_key() {
    let p = problems(
        r#"schema_version = 1
[[source]]
id = "@mix"
name = "Mix"
kind = "pipewire-audio"
node = "alsa_input.usb-mic"
"#,
    );
    let words: Vec<_> = p.iter().map(|p| p.to_string()).collect();
    assert_eq!(words.len(), 1, "{words:?}");
    assert!(
        words[0].contains("`@mix` is kept for the mixer's meters"),
        "{words:?}"
    );
}

#[test]
fn a_bus_reads_its_level_and_mute() {
    let c = Config::from_toml(
        r#"schema_version = 1
[[bus]]
id = "phones"
name = "Headphones"
volume = 0.5
mute = true

[[bus]]
id = "stage"
name = "Stage"
"#,
    )
    .unwrap();
    assert_eq!((c.buses[0].volume, c.buses[0].mute), (0.5, true));
    assert_eq!((c.buses[1].volume, c.buses[1].mute), (1.0, false));
    assert!(c.buses[0].extra.is_empty(), "{:?}", c.buses[0].extra);
}

fn app_audio(app: &str) -> String {
    format!(
        "schema_version = 1\n[[source]]\nid = \"music\"\nname = \"Music\"\nkind = \"app-audio\"\napp = {app}\n"
    )
}

#[test]
fn an_app_audio_source_is_keyed_by_its_app() {
    let c = Config::from_toml(&app_audio("\"spotify\"")).unwrap();
    assert_eq!(
        c.sources[0].kind,
        SourceKind::AppAudio {
            app: "spotify".into()
        }
    );
    assert!(!c.sources[0].kind.has_video());
}

#[test]
fn bad_app_audio_settings_are_problems() {
    let why = |app: &str| match &problems(&app_audio(app))[..] {
        [Problem::AppAudio { source, why }] if source == &id("music") => why.clone(),
        p => panic!("{p:?}"),
    };
    assert!(why("\"\"").starts_with("its app is empty"));
    assert!(why("\"  \"").starts_with("its app is empty"));
    assert_eq!(
        why("\" spotify\""),
        "its app ` spotify` has spaces around it: use `spotify`"
    );
    assert_eq!(
        why("\"spo\\ttify\""),
        "its app has control characters in it"
    );
    let err = Config::from_toml(&app_audio("\"\""))
        .unwrap_err()
        .to_string();
    assert!(err.contains("source `music`: its app is empty"), "{err}");
    // No `app` at all is a parse error, not a problem.
    assert!(
        Config::from_toml(
            "schema_version = 1\n[[source]]\nid = \"m\"\nname = \"M\"\nkind = \"app-audio\"\n"
        )
        .is_err()
    );
}

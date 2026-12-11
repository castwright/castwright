// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Mevo client against a fake camera over real TLS (castwright/castwright#444). The fake
//! answers as the real one did in the app's captured traffic (#89): `CMAN` frames, a
//! self-signed cert, notifications pushed between answers, `unapplied` for a setting the
//! current mode overrides, and a crop that follows `set_crop`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use castwright_mevo::controls::{self, Crop};
use castwright_mevo::session::{Client, Session, frame, read_frame};
use castwright_mevo::{Mevo, status};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{Map, Value, json};

/// The camera's state, and what it was asked.
#[derive(Default)]
struct Camera {
    settings: Map<String, Value>,
    asked: Vec<Value>,
    /// Refuse `set_crop` as the real camera did on 2026-12-11 (error 84), even started.
    block_crop: bool,
    /// A client opened a preview session: the real camera refuses crops until one has.
    started: bool,
}

fn camera() -> Camera {
    let presets: Vec<Value> = [
        "Auto",
        "Tungsten",
        "Daylight",
        "Cloudy",
        "Fluorescent",
        "2500K",
    ]
    .iter()
    .enumerate()
    .map(|(i, n)| json!({"id": i, "name": n}))
    .collect();
    let s = json!({
        "ev_correction": -0.6000000238418579,
        "white_balance_preset": 0,
        "white_balance_presets_list": presets,
        "white_balance_tint": 0,
        "white_balance_tint_limits": {"min_val": -20, "max_val": 20},
        "current_crop_region": {"current_crop_x": 0.0, "current_crop_y": 0.0,
                                "current_crop_width": 1920.0, "current_crop_height": 1080.0},
        "reset_crop_on_disconnect": true,
        "camera_battery_level": 100,
        "battery_temperature": 33.6640625,
        "wifi_signal": 3,
        "exposure_mode": 0,
        "exposure_gain": 465,
        // What must never be asked for or logged.
        "current_stream_config": {"twitch": {"access_token": "SECRET"}},
    });
    Camera {
        settings: s.as_object().unwrap().clone(),
        asked: Vec::new(),
        block_crop: false,
        started: false,
    }
}

fn answer(cam: &mut Camera, msg: &Value) -> Vec<Value> {
    cam.asked.push(msg.clone());
    let cmd = msg["command"].as_str().unwrap();
    let ok = |extra: Value| {
        let mut r = json!({"command": format!("{cmd}_result"), "result": true,
                           "error_code": 0, "error_description": ""});
        r.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        r
    };
    match cmd {
        "authorize" => vec![ok(
            json!({"protocol_version": 47, "studio_protocol_version": 1}),
        )],
        "get_settings" => {
            let mut r = ok(json!({}));
            for n in msg["settings"].as_array().unwrap() {
                let n = n.as_str().unwrap();
                if let Some(v) = cam.settings.get(n) {
                    r[n] = v.clone();
                }
            }
            vec![r]
        }
        "set_settings" => {
            let mut unapplied = Vec::new();
            let mut changed = Map::new();
            for (k, v) in msg.as_object().unwrap() {
                if k == "command" {
                    continue;
                }
                // Manual ISO while exposure is automatic, as the real camera did.
                if k == "exposure_gain" && cam.settings["exposure_mode"] == 0 {
                    unapplied.push(k.clone());
                    continue;
                }
                cam.settings.insert(k.clone(), v.clone());
                changed.insert(k.clone(), v.clone());
            }
            let mut note = json!({"command": "settings_updated_notification"});
            note.as_object_mut().unwrap().extend(changed);
            // The notification comes first, as it did on the wire.
            vec![note, ok(json!({"unapplied": unapplied}))]
        }
        "cancel_crop_move" => vec![ok(json!({}))],
        "start" => {
            cam.started = true;
            vec![ok(
                json!({"ffov_net_protocol_type": 1, "start_timestamp": 0, "enc_type": 2,
                           "audio_enc_format": 1}),
            )]
        }
        "set_crop" if cam.block_crop || !cam.started => vec![json!({
            "command": "set_crop_result", "result": false, "error_code": 84,
            "error_description": "Someone else is already blocking this camera. Please, try again later."
        })],
        "set_crop" => {
            let last = msg["transition_aray"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .clone();
            cam.settings.insert(
                "current_crop_region".into(),
                json!({"current_crop_x": last["x"], "current_crop_y": last["y"],
                       "current_crop_width": last["w"], "current_crop_height": last["h"]}),
            );
            let n = msg["transition_aray"].as_array().unwrap().len();
            vec![ok(json!({"accepted_items": n, "total_items": n}))]
        }
        "dismiss_crop" => vec![ok(json!({}))],
        _ => vec![json!({"command": format!("{cmd}_result"), "result": false,
                          "error_code": 3, "error_description": "unknown command"})],
    }
}

/// Serves `cam` on a free port; returns the address.
fn serve(cam: Arc<Mutex<Camera>>) -> String {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let certs = vec![CertificateDer::from(key.cert.der().to_vec())];
    let pk = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.key_pair.serialize_der()));
    let config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, pk)
            .unwrap(),
    );
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { continue };
            let conn = ServerConnection::new(config.clone()).unwrap();
            let mut s = StreamOwned::new(conn, tcp);
            let cam = cam.clone();
            std::thread::spawn(move || {
                while let Ok(msg) = read_frame(&mut s) {
                    let replies = answer(&mut cam.lock().unwrap(), &msg);
                    for r in replies {
                        if s.write_all(&frame(&r)).and_then(|()| s.flush()).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

fn values(v: &[(&str, i64)]) -> BTreeMap<String, i64> {
    v.iter().map(|(k, n)| (k.to_string(), *n)).collect()
}

fn value(c: &[castwright_core::device_controls::Control], id: &str) -> Option<i64> {
    c.iter().find(|c| c.id == id).and_then(|c| c.value)
}

#[test]
fn reads_the_cameras_controls_over_tls() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    assert_eq!(s.hello["protocol_version"], 47);
    let c = controls::list(&mut s).unwrap();
    assert_eq!(value(&c, "ev_correction"), Some(-6), "tenths of an EV");
    assert_eq!(value(&c, "zoom"), Some(100));
    assert_eq!(value(&c, "battery"), Some(100));
    assert_eq!(value(&c, "battery_temperature"), Some(337));
    let pan = c.iter().find(|c| c.id == "pan_x").unwrap();
    assert!(pan.inactive, "nothing to pan at 100 %");
    let wb = c.iter().find(|c| c.id == "white_balance_preset").unwrap();
    assert!(
        matches!(&wb.kind, castwright_core::device_controls::ControlKind::Menu { options } if options[2].label == "Daylight")
    );

    let cam = cam.lock().unwrap();
    let authorize = &cam.asked[0];
    assert_eq!(authorize["command"], "authorize");
    assert_eq!(authorize["password"], "");
    assert!(
        authorize["app_name"]
            .as_str()
            .unwrap()
            .starts_with("Castwright/")
    );
}

#[test]
fn never_asks_for_the_whole_settings_list() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    controls::apply(&mut s, &values(&[("zoom", 150)]), true).unwrap();
    for m in &cam.lock().unwrap().asked {
        if m["command"] == "get_settings" {
            let names = m["settings"].as_array().unwrap();
            assert!(!names.iter().any(|n| n == "current_stream_config"), "{m}");
            assert_eq!(names.len(), controls::SETTINGS.len());
        }
    }
}

#[test]
fn sets_picture_and_framing_and_keeps_the_crop() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    let a = controls::apply(
        &mut s,
        &values(&[
            ("ev_correction", 12),
            ("white_balance_preset", 2),
            ("white_balance_tint", -5),
            ("zoom", 200),
            ("pan_x", -50),
        ]),
        true,
    )
    .unwrap();
    assert_eq!(a.skipped, [], "{a:#?}");
    assert_eq!(value(&a.controls, "ev_correction"), Some(12));
    assert_eq!(value(&a.controls, "white_balance_preset"), Some(2));
    assert_eq!(value(&a.controls, "zoom"), Some(200));
    assert_eq!(value(&a.controls, "pan_x"), Some(-50));

    let cam = cam.lock().unwrap();
    assert_eq!(cam.settings["ev_correction"], 1.2);
    assert_eq!(
        cam.settings["reset_crop_on_disconnect"], false,
        "the zoom survives a disconnect"
    );
    let order: Vec<&str> = cam
        .asked
        .iter()
        .map(|m| m["command"].as_str().unwrap())
        .filter(|c| c.contains("crop"))
        .collect();
    assert_eq!(order, ["cancel_crop_move", "set_crop", "dismiss_crop"]);
    let crop = cam
        .asked
        .iter()
        .find(|m| m["command"] == "set_crop")
        .unwrap();
    assert_eq!(crop["transition_type"], "crop_move");
    let steps = crop["transition_aray"].as_array().unwrap();
    assert_eq!(steps.len(), controls::CROP_STEPS);
    let want = Crop::of_framing(200, -50, 0);
    assert_eq!(steps.last().unwrap()["w"], want.w);
    assert_eq!(steps.last().unwrap()["x"], want.x);
}

#[test]
fn strict_refuses_a_bad_value_and_sends_nothing() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    for bad in [
        ("zoom", 301),
        ("ev_correction", 31),
        ("white_balance_preset", 99),
        ("iris", 1),
    ] {
        assert!(
            controls::apply(&mut s, &values(&[bad]), true).is_err(),
            "{bad:?}"
        );
    }
    assert!(
        !cam.lock()
            .unwrap()
            .asked
            .iter()
            .any(|m| m["command"] == "set_settings" || m["command"] == "set_crop")
    );
}

#[test]
fn saved_values_skip_what_doesnt_fit_and_pan_waits_for_zoom() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    let a = controls::apply(
        &mut s,
        &values(&[("pan_x", 40), ("iris", 3), ("ev_correction", -10)]),
        false,
    )
    .unwrap();
    let skipped: Vec<&str> = a.skipped.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(skipped, ["iris", "pan_x"]);
    assert_eq!(value(&a.controls, "ev_correction"), Some(-10));
}

#[test]
fn an_unknown_command_is_the_cameras_error() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam);
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    let e = s.call(json!({"command": "self_destruct"})).unwrap_err();
    assert!(
        e.contains("refused `self_destruct`") && e.contains("unknown command"),
        "{e}"
    );
}

#[test]
fn mevo_adds_the_announcement_to_the_settings() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam);
    let w = status::Watcher::none();
    let mut txt = BTreeMap::new();
    txt.insert("busy".to_string(), "false".to_string());
    txt.insert("streaming".to_string(), "true".to_string());
    w.insert(status::Status::from_txt(
        "mevo-x",
        vec!["127.0.0.1".parse().unwrap()],
        txt,
    ));
    let m = Mevo::new(Arc::new(w));
    let c = m.list(&addr).unwrap();
    assert_eq!(value(&c, "streaming"), Some(1));
    assert!(
        c.iter().all(|c| c.id != "busy"),
        "not held by anyone else, so not shown"
    );
}

// A stream that's not TLS at all: a camera that speaks something else fails cleanly.
#[test]
fn a_port_that_isnt_a_mevo_fails_cleanly() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = l.accept() {
            let mut b = [0u8; 512];
            let _ = s.read(&mut b);
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        }
    });
    let e = Session::open(&addr, &Client::castwright()).err().unwrap();
    assert!(!e.is_empty());
}

/// The real camera refused a crop with nobody holding it (2026-12-11). The picture settings
/// still go on, zoom comes back skipped with the camera's words, and the camera's
/// `reset_crop_on_disconnect` is left as it was.
#[test]
fn a_refused_crop_skips_framing_and_changes_nothing_else() {
    let mut c = camera();
    c.block_crop = true;
    let cam = Arc::new(Mutex::new(c));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    let a = controls::apply(
        &mut s,
        &values(&[("zoom", 150), ("ev_correction", 5)]),
        true,
    )
    .unwrap();
    assert_eq!(
        value(&a.controls, "ev_correction"),
        Some(5),
        "the picture still changes"
    );
    assert_eq!(value(&a.controls, "zoom"), Some(100));
    assert_eq!(a.skipped.len(), 1, "{a:#?}");
    assert_eq!(a.skipped[0].id, "zoom");
    assert!(
        a.skipped[0].reason.contains("blocking this camera"),
        "{a:#?}"
    );
    let cam = cam.lock().unwrap();
    assert_eq!(cam.settings["reset_crop_on_disconnect"], true, "untouched");
    assert!(!cam.asked.iter().any(|m| m["command"] == "dismiss_crop"));
}

/// The camera takes crops only after `start` (2026-12-11): the client opens a small preview
/// session first, once, at this end's own address.
#[test]
fn a_crop_opens_a_preview_session_first() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    let a = controls::apply(&mut s, &values(&[("zoom", 150)]), true).unwrap();
    assert_eq!(a.skipped, [], "{a:#?}");
    let a = controls::apply(&mut s, &values(&[("zoom", 120)]), true).unwrap();
    assert_eq!(a.skipped, [], "{a:#?}");
    let cam = cam.lock().unwrap();
    let starts: Vec<&Value> = cam
        .asked
        .iter()
        .filter(|m| m["command"] == "start")
        .collect();
    assert_eq!(starts.len(), 1, "once per session");
    assert_eq!(starts[0]["socks_ip"], "127.0.0.1", "at this end's address");
    assert_eq!(
        (starts[0]["width"].as_u64(), starts[0]["height"].as_u64()),
        (Some(640), Some(360))
    );
    let first_start = cam
        .asked
        .iter()
        .position(|m| m["command"] == "start")
        .unwrap();
    let first_crop = cam
        .asked
        .iter()
        .position(|m| m["command"] == "set_crop")
        .unwrap();
    assert!(first_start < first_crop);
}

/// Picture settings alone open no preview session.
#[test]
fn picture_settings_alone_dont_start_anything() {
    let cam = Arc::new(Mutex::new(camera()));
    let addr = serve(cam.clone());
    let mut s = Session::open(&addr, &Client::castwright()).unwrap();
    controls::apply(&mut s, &values(&[("ev_correction", 3)]), true).unwrap();
    assert!(
        !cam.lock()
            .unwrap()
            .asked
            .iter()
            .any(|m| m["command"] == "start")
    );
}

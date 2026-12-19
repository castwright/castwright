// SPDX-License-Identifier: AGPL-3.0-or-later
//! PipeWire audio input against a real node, named in the environment:
//!
//! ```sh
//! CW_TEST_PW_AUDIO_NODE=alsa_input.usb-… cargo test -p castwright-media --features gst --test pipewire_audio
//! ```
#![cfg(feature = "gst")]

use std::thread::sleep;
use std::time::{Duration, Instant};

use castwright_core::model::{AudioPolicy, Id, Source, SourceKind};
use castwright_core::unit::{Unit, UnitHealth};
use castwright_media::{MediaCaps, source_unit};

fn mic(node: &str) -> Source {
    Source {
        fallback: None,
        id: Id::new("mic"),
        name: "mic".into(),
        kind: SourceKind::PipewireAudio { node: node.into() },
        audio: AudioPolicy::Use,
        volume: 1.0,
        mute: false,
        offset_ms: 0,
        video_delay_ms: 0,
        profiles: Vec::new(),
        extra: Default::default(),
    }
}

fn settle(u: &mut dyn Unit, secs: u64) -> UnitHealth {
    let t0 = Instant::now();
    loop {
        let h = u.health();
        if matches!(h, UnitHealth::Live { fps: Some(_) } | UnitHealth::Failed(_))
            || t0.elapsed() > Duration::from_secs(secs)
        {
            return h;
        }
        sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_real_audio_node_goes_live() {
    let Ok(node) = std::env::var("CW_TEST_PW_AUDIO_NODE") else {
        eprintln!("skipping: set CW_TEST_PW_AUDIO_NODE to a PipeWire audio source node name");
        return;
    };
    let mut u = source_unit(&mic(&node), MediaCaps::detect()).unwrap();
    u.start().unwrap();
    let h = settle(u.as_mut(), 6);
    eprintln!("{node}: {h:?}");
    assert!(matches!(h, UnitHealth::Live { .. }), "{h:?}");
    u.stop();
}

#[test]
fn a_missing_node_does_not_go_live() {
    if std::env::var("CW_TEST_PW_AUDIO_NODE").is_err() {
        eprintln!("skipping: needs a PipeWire session (set CW_TEST_PW_AUDIO_NODE)");
        return;
    }
    let mut u = source_unit(&mic("alsa_input.no-such-device"), MediaCaps::detect()).unwrap();
    let h = match u.start() {
        Err(e) => UnitHealth::Failed(e),
        Ok(()) => {
            sleep(Duration::from_secs(4));
            u.health()
        }
    };
    eprintln!("missing node: {h:?}");
    assert!(
        !matches!(h, UnitHealth::Live { .. }),
        "a missing mic must not look live: {h:?}"
    );
}

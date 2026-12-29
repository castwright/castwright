// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fixtures and tests for bench streams (#686): the job card, the title gate, whitelist
//! filtering and cooldowns.

use super::*;
use crate::chat::User;
use serde_json::json;

/// A data channel as benchhud and the API would leave it, PII included.
fn channel() -> BTreeMap<String, Value> {
    serde_json::from_str(include_str!("fixtures/channel.json")).unwrap()
}

fn fixture(name: &str) -> Value {
    serde_json::from_str(match name {
        "titles" => include_str!("fixtures/titles.json"),
        "statuses" => include_str!("fixtures/statuses.json"),
        _ => unreachable!(),
    })
    .unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

/// The default whitelist with `thermal.*` and `job.fault` (both on it by default).
fn on_air(values: &BTreeMap<String, Value>, w: &Whitelist) -> impl Fn(&str) -> Option<Value> {
    let values = values.clone();
    let w = w.clone();
    move |k: &str| values.get(k).filter(|_| w.allows(k)).cloned()
}

fn chat(platform: Platform, name: &str, text: &str, roles: &[&str]) -> ChatMessage {
    ChatMessage {
        id: format!("m-{name}-{text}"),
        at: "2026-12-20T20:00:00Z".into(),
        platform,
        channel: "c".into(),
        user: User {
            id: format!("id-{name}"),
            display: name.into(),
            login: None,
            color: None,
            roles: roles.iter().map(|r| r.to_string()).collect(),
        },
        parts: vec![Part::Text { text: text.into() }],
        kind: Kind::Chat,
        provider: "dx".into(),
    }
}

const T0: u64 = 1_800_000_000_000;
const TITLE: Option<&str> = Some("BENCH: iPhone 12 no power");

// ---- the job ----------------------------------------------------------------------------

#[test]
fn statuses_map_onto_the_four() {
    let f = fixture("statuses");
    for (want, raws) in f.as_object().unwrap() {
        for raw in strings(raws) {
            let got = JobStatus::from_raw(&raw).map(JobStatus::as_str);
            let want = (want != "none").then_some(want.as_str());
            assert_eq!(got, want, "{raw:?}");
        }
    }
}

#[test]
fn the_job_card_comes_from_on_air_keys_only() {
    let values = channel();
    let job = Job::from_on_air(on_air(&values, &Whitelist::default())).unwrap();
    assert_eq!(
        job,
        Job {
            id: Some("42".into()),
            device: "iPhone 12".into(),
            board_id: Some("820-02020".into()),
            fault: Some("No power after a drop".into()),
            status: Some(JobStatus::Diagnosing),
            status_raw: Some("in_progress".into()),
            status_label: Some("Diagnosing".into()),
        }
    );
    let shown = serde_json::to_string(&job).unwrap();
    assert!(
        !shown.contains("Jo Bloggs") && !shown.contains("bath"),
        "{shown}"
    );

    // A whitelist without the fault leaves it off the card.
    let narrow = Whitelist::new(["job.device", "job.status"]);
    let job = Job::from_on_air(on_air(&values, &narrow)).unwrap();
    assert_eq!((job.fault, job.id), (None, None));
    assert_eq!(job.status, Some(JobStatus::Diagnosing));
}

#[test]
fn no_job_when_nothing_is_selected_or_there_is_no_device() {
    let mut values = channel();
    values.insert("job.device".into(), Value::Null);
    assert_eq!(
        Job::from_on_air(on_air(&values, &Whitelist::default())),
        None
    );
    // Device off the whitelist: no card at all.
    let values = channel();
    assert_eq!(
        Job::from_on_air(on_air(&values, &Whitelist::new(["job.status"]))),
        None
    );
}

#[test]
fn a_status_nothing_maps_keeps_its_words() {
    let mut values = channel();
    values.insert("job.status".into(), json!("quoted"));
    let job = Job::from_on_air(on_air(&values, &Whitelist::default())).unwrap();
    assert_eq!(job.status, None);
    assert_eq!(job.status_label.as_deref(), Some("quoted"));
}

// ---- the title gate ---------------------------------------------------------------------

#[test]
fn the_title_gate_wants_the_whole_word_in_capitals() {
    let f = fixture("titles");
    for t in strings(&f["gated_in"]) {
        assert!(title_allows("BENCH", &t), "{t:?} should pass");
    }
    for t in strings(&f["gated_out"]) {
        assert!(!title_allows("BENCH", &t), "{t:?} should not pass");
    }
    assert!(title_allows("", "anything"));
    assert!(title_allows("REPAIR", "REPAIR: Switch"));
}

#[test]
fn meter_commands_only_answer_on_a_bench_stream() {
    let c = BenchConfig::default();
    let mut m = Meters::default();
    let w = Whitelist::default();
    let v = channel();
    let ask = chat(Platform::Twitch, "viewer", "!volts", &[]);
    for t in strings(&fixture("titles")["gated_out"]) {
        assert_eq!(
            m.on_chat(&c, &ask, Some(&t), &w, &v, T0),
            Err(Quiet::NotABenchStream),
            "{t:?}"
        );
    }
    assert_eq!(
        m.on_chat(&c, &ask, None, &w, &v, T0),
        Err(Quiet::NotABenchStream),
        "no title read: quiet"
    );
    assert!(m.on_chat(&c, &ask, TITLE, &w, &v, T0).is_ok());
    // Off is off, whatever the title.
    let off = BenchConfig {
        meters: false,
        ..BenchConfig::default()
    };
    let ask = chat(Platform::Twitch, "viewer", "!amps", &[]);
    assert_eq!(
        Meters::default().on_chat(&off, &ask, TITLE, &w, &v, T0),
        Err(Quiet::Off)
    );
}

// ---- whitelist filtering ----------------------------------------------------------------

fn read(cmd: MeterCommand, w: &Whitelist, v: &BTreeMap<String, Value>) -> Vec<(String, String)> {
    readings(cmd, BenchConfig::default().keys(cmd), w, v)
}

fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
    p.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn readings_come_from_the_whitelist_and_the_dmm_goes_with_its_unit() {
    let w = Whitelist::default();
    let v = channel();
    assert_eq!(
        read(MeterCommand::Volts, &w, &v),
        pairs(&[("PSU", "12.00 V"), ("DMM", "3.301 V")])
    );
    // The DMM is on volts, so `!amps` gets the PSU alone.
    assert_eq!(
        read(MeterCommand::Amps, &w, &v),
        pairs(&[("PSU", "0.512 A")])
    );
    // thermal.* in key order; a number reads as °C; null is left out.
    assert_eq!(
        read(MeterCommand::Temp, &w, &v),
        pairs(&[("board", "41.2 °C"), ("cpu", "63.5 °C")])
    );
    let mut amps = v.clone();
    amps.insert("dmm.unit".into(), json!("mA"));
    amps.insert("dmm.value".into(), json!("12.7"));
    assert_eq!(
        read(MeterCommand::Amps, &w, &amps),
        pairs(&[("PSU", "0.512 A"), ("DMM", "12.7 mA")])
    );
    assert_eq!(
        read(MeterCommand::Volts, &w, &amps),
        pairs(&[("PSU", "12.00 V")])
    );
}

#[test]
fn benchhuds_own_format_gets_its_units() {
    // As benchhud 0.41.3 sends it: bare PSU numbers, and the DMM's unit on its value.
    let w = Whitelist::default();
    let mut v = channel();
    for (k, x) in [
        ("psu.voltage", "0.00"),
        ("psu.current", "0.51"),
        ("dmm.mode", "VOLT:DC"),
        ("dmm.value", "+0.0007V"),
        ("dmm.unit", ""),
    ] {
        v.insert(k.into(), json!(x));
    }
    assert_eq!(
        read(MeterCommand::Volts, &w, &v),
        pairs(&[("PSU", "0.00 V"), ("DMM", "+0.0007 V")])
    );
    assert_eq!(
        read(MeterCommand::Amps, &w, &v),
        pairs(&[("PSU", "0.51 A")])
    );
    // The unit decides the command: milliamps go with `!amps`.
    v.insert("dmm.value".into(), json!("-12.7mA"));
    assert_eq!(
        read(MeterCommand::Amps, &w, &v),
        pairs(&[("PSU", "0.51 A"), ("DMM", "-12.7 mA")])
    );
    // No number, or no unit anywhere: left out rather than guessed. Same for a blank PSU.
    for x in ["OL", "ERR", "3.301", "--", ""] {
        v.insert("dmm.value".into(), json!(x));
        assert_eq!(
            read(MeterCommand::Volts, &w, &v),
            pairs(&[("PSU", "0.00 V")]),
            "{x}"
        );
    }
    v.insert("psu.voltage".into(), json!(""));
    assert!(read(MeterCommand::Volts, &w, &v).is_empty());
}

#[test]
fn a_reading_off_the_whitelist_is_never_given() {
    let v = channel();
    // Only the PSU on air: no DMM, no thermals.
    let w = Whitelist::new(["psu.*"]);
    assert_eq!(
        read(MeterCommand::Volts, &w, &v),
        pairs(&[("PSU", "12.00 V")])
    );
    assert!(read(MeterCommand::Temp, &w, &v).is_empty());
    // The DMM value without its unit on air isn't given either.
    let w = Whitelist::new(["psu.*", "dmm.value"]);
    assert_eq!(
        read(MeterCommand::Volts, &w, &v),
        pairs(&[("PSU", "12.00 V")])
    );
    // A command configured to read anything still only gets on-air keys, and never a
    // customer, a serial or symptoms.
    let any = vec!["*".to_string()];
    let got = readings(MeterCommand::Volts, &any, &Whitelist::default(), &v);
    let text = format!("{got:?}");
    assert!(
        !text.contains("Jo Bloggs") && !text.contains("bath"),
        "{text}"
    );
    assert!(
        !text.contains("31"),
        "viewers aren't on air by default: {text}"
    );
    let got = readings(MeterCommand::Volts, &any, &Whitelist::new(["*"]), &v);
    let text = format!("{got:?}");
    assert!(
        !text.contains("Jo Bloggs") && !text.contains("bath"),
        "{text}"
    );
}

#[test]
fn a_dropped_meter_feed_gives_no_stale_readings() {
    let mut v = channel();
    v.insert("benchhud.meter".into(), json!(false));
    let w = Whitelist::default();
    assert!(read(MeterCommand::Volts, &w, &v).is_empty());
    // Thermals aren't benchhud's meter, so they still answer.
    assert_eq!(read(MeterCommand::Temp, &w, &v).len(), 2);
    let c = BenchConfig::default();
    let r = Meters::default()
        .on_chat(
            &c,
            &chat(Platform::Youtube, "v", "!volts", &[]),
            TITLE,
            &w,
            &v,
            T0,
        )
        .unwrap();
    assert_eq!(r.text, "@v no live volts reading right now.");
    assert_eq!(r.platform, Platform::Youtube);
}

// ---- cooldowns ----------------------------------------------------------------------------

#[test]
fn each_command_cools_down_on_its_own_per_platform() {
    let c = BenchConfig {
        cooldown_secs: 30,
        ..BenchConfig::default()
    };
    let (w, v) = (Whitelist::default(), channel());
    let mut m = Meters::default();
    let mut ask = |who: &str, text: &str, p: Platform, roles: &[&str], at: u64| {
        m.on_chat(&c, &chat(p, who, text, roles), TITLE, &w, &v, at)
    };
    let r = ask("a", "!volts", Platform::Twitch, &[], T0).unwrap();
    assert_eq!(r.text, "@a PSU 12.00 V · DMM 3.301 V");
    // Someone else, same command, same platform: cooling down.
    assert_eq!(
        ask("b", "!VOLTS", Platform::Twitch, &[], T0 + 29_999),
        Err(Quiet::Cooldown)
    );
    // Another command, or the same one on YouTube, isn't.
    assert!(ask("b", "!amps", Platform::Twitch, &[], T0 + 1_000).is_ok());
    assert!(ask("c", "!volts", Platform::Youtube, &[], T0 + 1_000).is_ok());
    // A moderator skips it, and doesn't restart it for everyone else... but does take a turn.
    assert!(
        ask(
            "mod",
            "!volts",
            Platform::Twitch,
            &["moderator"],
            T0 + 5_000
        )
        .is_ok()
    );
    assert_eq!(
        ask("b", "!volts", Platform::Twitch, &[], T0 + 30_000),
        Err(Quiet::Cooldown),
        "the moderator's answer started a new cooldown"
    );
    assert!(ask("b", "!volts", Platform::Twitch, &[], T0 + 35_000).is_ok());
    assert!(
        ask(
            "x",
            "!amps",
            Platform::Twitch,
            &["broadcaster"],
            T0 + 35_001
        )
        .is_ok()
    );
}

#[test]
fn a_cooldown_of_zero_answers_every_time_and_non_commands_are_ignored() {
    let c = BenchConfig {
        cooldown_secs: 0,
        ..BenchConfig::default()
    };
    let (w, v) = (Whitelist::default(), channel());
    let mut m = Meters::default();
    for _ in 0..3 {
        assert!(
            m.on_chat(
                &c,
                &chat(Platform::Twitch, "a", "!temp", &[]),
                TITLE,
                &w,
                &v,
                T0
            )
            .is_ok()
        );
    }
    for text in [
        "volts",
        "! volts",
        "what's the !volts",
        "!voltage-ish",
        "!points",
    ] {
        assert_eq!(
            m.on_chat(
                &c,
                &chat(Platform::Twitch, "a", text, &[]),
                TITLE,
                &w,
                &v,
                T0
            ),
            Err(Quiet::NotACommand),
            "{text}"
        );
    }
    let mut sys = chat(Platform::Twitch, "a", "!volts", &[]);
    sys.kind = Kind::System;
    assert_eq!(
        m.on_chat(&c, &sys, TITLE, &w, &v, T0),
        Err(Quiet::NotACommand)
    );
}

// ---- config ---------------------------------------------------------------------------------

#[test]
fn bench_config_reads_and_refuses_bad_values() {
    let t: toml::Table = toml::from_str(
        r#"
        [bench]
        title_keyword = "REPAIR"
        cooldown_secs = 10
        [bench.keys]
        temp = ["thermal.board"]
        "#,
    )
    .unwrap();
    let (c, problems) = BenchConfig::from_config(&t);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(c.title_keyword, "REPAIR");
    assert_eq!(c.cooldown_secs, 10);
    assert_eq!(c.keys.temp, ["thermal.board"]);
    assert_eq!(c.keys.volts, MeterKeys::default().volts);
    assert!(c.meters);

    for bad in ["[bench]\ncooldown_secs = 99999", "[bench]\nnope = 1"] {
        let t: toml::Table = toml::from_str(bad).unwrap();
        let (c, problems) = BenchConfig::from_config(&t);
        assert_eq!(c, BenchConfig::default());
        assert_eq!(problems.len(), 1, "{bad}");
    }
    assert_eq!(
        BenchConfig::from_config(&toml::Table::new()),
        (BenchConfig::default(), vec![])
    );
}

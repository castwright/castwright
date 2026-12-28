// SPDX-License-Identifier: AGPL-3.0-or-later
//! DJ streams (#685): packets from fixtures, the dbserver's messages, picking the deck, the
//! tracklist, `!id` and the gate.

use super::dbserver::{self, Field, Message};
use super::fixtures::{bytes, status_with};
use super::packets::{self, Packet, Slot, flags};
use super::*;
use crate::chat::{Part, User};

const T0: u64 = 1_800_000_000_000;

fn status(name: &str) -> CdjStatus {
    status_from(&bytes(name))
}

fn status_from(b: &[u8]) -> CdjStatus {
    match packets::parse(packets::STATUS_PORT, b) {
        Some(Packet::Status(s)) => s,
        other => panic!("not a status: {other:?}"),
    }
}

// ---- packets ----------------------------------------------------------------------------

#[test]
fn a_player_s_keep_alive_gives_its_number_and_address() {
    let Some(Packet::KeepAlive(k)) = packets::parse(50000, &bytes("keepalive_cdj")) else {
        panic!()
    };
    assert_eq!(k.name, "CDJ-2000NXS2");
    assert_eq!(k.device, 2);
    assert_eq!(k.kind, 1);
    assert_eq!(k.mac, [0x00, 0xe0, 0x36, 0x12, 0x34, 0x56]);
    assert_eq!(k.ip, Ipv4Addr::new(192, 168, 1, 102));

    let Some(Packet::KeepAlive(m)) = packets::parse(50000, &bytes("keepalive_djm")) else {
        panic!()
    };
    assert_eq!((m.device, m.kind), (33, 2));
    assert_eq!(m.name, "DJM-900NXS2");
}

#[test]
fn a_beat_packet_gives_bpm_and_beat_in_bar() {
    let Some(Packet::Beat(b)) = packets::parse(50001, &bytes("beat")) else {
        panic!()
    };
    assert_eq!(b.device, 1);
    assert_eq!(b.bpm, Some(128.0));
    assert_eq!(b.pitch, packets::PITCH_NORMAL);
    assert_eq!(b.beat_in_bar, 3);
}

#[test]
fn a_nexus_status_on_air_and_master() {
    let s = status("status_master_on_air");
    assert_eq!(s.name, "CDJ-2000NXS2");
    assert_eq!(s.device, 1);
    assert!(s.playing() && s.master() && s.on_air() && !s.synced());
    assert_eq!(s.play_state, 3);
    assert_eq!(
        s.track,
        Some(TrackRef {
            player: 1,
            slot: Slot::Usb,
            kind: TrackType::Rekordbox,
            id: 0x1234
        })
    );
    assert_eq!(s.bpm, Some(128.0));
    assert!((s.pitch_percent() - 1.5625).abs() < 1e-9);
    assert_eq!(s.effective_bpm(), Some(130.0));
    assert_eq!(s.beat, Some(257));
}

#[test]
fn a_cdj_3000_status_from_another_player_s_sd() {
    let s = status("status_cdj3000_off_air");
    assert_eq!(s.device, 2);
    assert!(s.playing() && !s.on_air() && !s.master());
    let t = s.track.unwrap();
    assert_eq!((t.player, t.slot, t.id), (3, Slot::Sd, 77));
    assert_eq!(s.effective_bpm(), Some(124.0));
}

#[test]
fn a_paused_deck_and_an_empty_one() {
    let s = status("status_paused_on_air");
    assert!(!s.playing() && s.on_air());
    assert_eq!(s.play_state, 6);
    assert_eq!(s.beat, None);
    assert!((s.pitch_percent() + 6.25).abs() < 1e-9);
    assert_eq!(s.effective_bpm(), Some(131.3));

    let e = status("status_empty");
    assert_eq!(e.track, None);
    assert_eq!(e.bpm, None);
    assert_eq!(e.effective_bpm(), None);
}

#[test]
fn junk_and_short_packets_are_none() {
    let full = bytes("status_master_on_air");
    // Cut short of the smallest layout.
    assert_eq!(packets::parse(50002, &full[..0xcf]), None);
    // The right bytes on the wrong port.
    assert_eq!(packets::parse(50000, &full), None);
    assert_eq!(packets::parse(50001, &full), None);
    // Bad magic.
    let mut bad = full.clone();
    bad[0] = b'X';
    assert_eq!(packets::parse(50002, &bad), None);
    assert_eq!(packets::parse(50002, &[]), None);
    assert_eq!(packets::parse(50000, &bytes("keepalive_cdj")[..0x30]), None);
    // A type this listener doesn't read (a mixer status, 0x29).
    let mut mixer = full;
    mixer[0x0a] = 0x29;
    assert_eq!(packets::parse(50002, &mixer), None);
}

#[test]
fn every_prefix_of_every_fixture_parses_or_is_none() {
    for (name, port) in [
        ("keepalive_cdj", 50000),
        ("beat", 50001),
        ("status_cdj3000_off_air", 50002),
    ] {
        let b = bytes(name);
        for n in 0..b.len() {
            let _ = packets::parse(port, &b[..n]);
        }
    }
}

#[test]
fn our_keep_alive_reads_back_like_a_player_s() {
    let ip = Ipv4Addr::new(192, 168, 1, 50);
    let b = packets::keepalive("castwright", 7, packets::mac_for(ip), ip);
    assert_eq!(b.len(), 0x36);
    // The same frame as a real player's from 0x20 on: 01 02, the length, number, kind.
    let cdj = bytes("keepalive_cdj");
    assert_eq!(&b[..0x0c], &cdj[..0x0c]);
    assert_eq!(&b[0x20..0x24], &cdj[0x20..0x24]);
    let Some(Packet::KeepAlive(k)) = packets::parse(50000, &b) else {
        panic!()
    };
    assert_eq!(k.name, "castwright");
    assert_eq!((k.device, k.kind), (7, 1));
    assert_eq!(k.ip, ip);
    assert_eq!(k.mac, [0x02, 0x00, 192, 168, 1, 50]);
}

// ---- dbserver ---------------------------------------------------------------------------

#[test]
fn fields_round_trip() {
    for f in [
        Field::U8(7),
        Field::U16(0x2002),
        Field::U32(0x8723_49ae),
        Field::Blob(vec![1, 2, 3]),
        Field::Str("Señora Bassline ♫".into()),
        Field::Str(String::new()),
    ] {
        let mut b = Vec::new();
        f.encode(&mut b);
        assert_eq!(Field::decode(&b).unwrap(), Some((f.clone(), b.len())));
        // Short: wait for more.
        assert_eq!(Field::decode(&b[..b.len() - 1]).unwrap(), None);
    }
    assert!(Field::decode(&[0x99]).is_err());
}

#[test]
fn the_port_query_and_greeting_are_the_documented_bytes() {
    assert_eq!(dbserver::PORT_QUERY.len(), 19);
    assert_eq!(&dbserver::PORT_QUERY[..4], &[0, 0, 0, 0x0f]);
    assert_eq!(&dbserver::PORT_QUERY[4..], b"RemoteDBServer\0");
    assert_eq!(dbserver::greeting(), vec![0x11, 0, 0, 0, 1]);
}

#[test]
fn a_metadata_request_s_bytes() {
    let m = dbserver::metadata_request(1, 2, Slot::Usb.byte(), TrackType::Rekordbox.byte(), 0x1234);
    let b = m.encode();
    #[rustfmt::skip]
    let want: Vec<u8> = vec![
        0x11, 0x87, 0x23, 0x49, 0xae,       // magic
        0x11, 0, 0, 0, 1,                   // transaction 1
        0x10, 0x20, 0x02,                   // type 2002
        0x0f, 2,                            // two arguments
        0x14, 0, 0, 0, 12, 6, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // tags: number, number
        0x11, 2, 1, 3, 1,                   // DMST: player 2, menu 1, USB, rekordbox
        0x11, 0, 0, 0x12, 0x34,             // rekordbox id
    ];
    assert_eq!(b, want);
    assert_eq!(Message::decode(&b).unwrap(), Some((m, b.len())));
}

#[test]
fn setup_and_render_requests() {
    let s = dbserver::setup(3);
    assert_eq!(s.tx, 0xffff_fffe);
    assert_eq!(s.kind, 0);
    assert_eq!(s.args, vec![Field::U32(3)]);
    let r = dbserver::render_request(2, 3, 2, 1, 11);
    assert_eq!(r.kind, 0x3000);
    let nums: Vec<u32> = r.args.iter().filter_map(Field::number).collect();
    assert_eq!(nums, vec![0x0301_0201, 0, 11, 0, 11, 0]);
}

#[test]
fn reading_the_answers_from_fixtures() {
    let b = bytes("db_setup_answer");
    let (m, n) = Message::decode(&b).unwrap().unwrap();
    assert_eq!(n, b.len());
    assert_eq!((m.tx, m.kind), (0xffff_fffe, 0x4000));

    let (m, _) = Message::decode(&bytes("db_available")).unwrap().unwrap();
    assert_eq!(dbserver::available_count(&m), Some(3));

    // The render answer is five messages back to back.
    let b = bytes("db_render");
    let mut at = 0;
    let mut msgs = Vec::new();
    while at < b.len() {
        let (m, n) = Message::decode(&b[at..]).unwrap().unwrap();
        msgs.push(m);
        at += n;
    }
    let kinds: Vec<u16> = msgs.iter().map(|m| m.kind).collect();
    assert_eq!(kinds, vec![0x4001, 0x4101, 0x4101, 0x4101, 0x4201]);
    assert_eq!(
        dbserver::title_artist(&msgs),
        (
            Some("Drum Machine Ballet".into()),
            Some("Señora Bassline".into())
        )
    );
    // Every cut of the stream waits for more instead of failing.
    for cut in 1..b.len() {
        let r = Message::decode(&b[..cut]).unwrap();
        assert!(r.is_none() || r.unwrap().1 <= cut);
    }
}

#[test]
fn a_bad_magic_is_an_error() {
    let mut b = bytes("db_available");
    b[1] = 0;
    assert!(Message::decode(&b).is_err());
}

#[test]
fn which_number_to_ask_the_dbserver_as() {
    // Ours when it's 1–4.
    assert_eq!(dbserver::asking_number(3, 1, &[1, 2, 3]), Some(3));
    // A free one of 1–4.
    assert_eq!(dbserver::asking_number(7, 1, &[1, 2, 33]), Some(3));
    // All four taken: another real player's, never the one asked.
    assert_eq!(dbserver::asking_number(7, 1, &[1, 2, 3, 4]), Some(2));
    assert_eq!(dbserver::asking_number(7, 2, &[1, 2, 3, 4]), Some(1));
}

// ---- picking the deck -------------------------------------------------------------------

fn decks(list: &[Vec<u8>]) -> Decks {
    let mut d = Decks::default();
    for b in list {
        d.status(status_from(b), T0);
    }
    d
}

const PLAY: u8 = flags::PLAY;
const ON: u8 = flags::PLAY | flags::ON_AIR;
const MASTER_ON: u8 = flags::PLAY | flags::ON_AIR | flags::MASTER;

#[test]
fn the_on_air_master_wins() {
    let d = decks(&[
        status_with("status_master_on_air", 1, ON),
        status_with("status_master_on_air", 2, MASTER_ON),
        status_with("status_master_on_air", 3, PLAY),
    ]);
    assert_eq!(pick(&d, None), Some(2));
    assert_eq!(pick(&d, Some(1)), Some(2));
}

#[test]
fn a_master_off_air_doesn_t_count() {
    // Deck 2 is master but its fader's down; deck 1 is the one the room hears.
    let d = decks(&[
        status_with("status_master_on_air", 1, ON),
        status_with("status_master_on_air", 2, PLAY | flags::MASTER),
    ]);
    assert_eq!(pick(&d, None), Some(1));
}

#[test]
fn two_on_air_with_no_master_keeps_the_current_one() {
    let d = decks(&[
        status_with("status_master_on_air", 1, ON),
        status_with("status_master_on_air", 2, ON),
    ]);
    assert_eq!(pick(&d, Some(2)), Some(2));
    assert_eq!(pick(&d, Some(4)), Some(1));
    assert_eq!(pick(&d, None), Some(1));
}

#[test]
fn with_no_mixer_any_playing_deck_counts() {
    // No deck has the on-air flag: no DJM is telling them.
    let d = decks(&[
        status_with("status_master_on_air", 1, PLAY),
        status_with("status_master_on_air", 3, PLAY | flags::MASTER),
    ]);
    assert_eq!(pick(&d, None), Some(3));
}

#[test]
fn paused_and_empty_decks_never_count() {
    let d = decks(&[bytes("status_paused_on_air"), bytes("status_empty")]);
    assert_eq!(pick(&d, None), None);
    // A playing deck with nothing loaded (it can't really, but the flag says so).
    let d = decks(&[status_with("status_empty", 4, ON)]);
    assert_eq!(pick(&d, None), None);
}

#[test]
fn a_quiet_deck_expires() {
    let mut d = decks(&[status_with("status_master_on_air", 1, ON)]);
    d.address(1, Ipv4Addr::new(192, 168, 1, 101), T0);
    d.expire(T0 + DECK_TIMEOUT_MS - 1);
    assert_eq!(pick(&d, None), Some(1));
    d.expire(T0 + DECK_TIMEOUT_MS);
    assert_eq!(pick(&d, None), None);
    assert_eq!(d.ip(1), Some(Ipv4Addr::new(192, 168, 1, 101)));
    assert_eq!(d.seen(), vec![1]);
}

// ---- now playing and the tracklist ------------------------------------------------------

fn np(name: &str, md: &FakeMetadata) -> NowPlaying {
    let s = status(name);
    let t = s.track.unwrap();
    let info = md.lookup(&t, Ipv4Addr::LOCALHOST, 1).unwrap_or_default();
    NowPlaying::from_status(&s, t, &info)
}

fn metadata() -> FakeMetadata {
    FakeMetadata::default()
        .with(1, 0x1234, "Drum Machine Ballet", "Señora Bassline")
        .with(3, 77, "Low End Theory", "The Subs")
}

#[test]
fn now_playing_keys_for_the_overlay() {
    let n = np("status_master_on_air", &metadata());
    assert_eq!(n.line(), "Señora Bassline – Drum Machine Ballet");
    let keys: BTreeMap<_, _> = NowPlaying::keys(Some(&n)).into_iter().collect();
    assert_eq!(keys["dj.title"], "Drum Machine Ballet");
    assert_eq!(keys["dj.artist"], "Señora Bassline");
    assert_eq!(keys["dj.bpm"], 130.0);
    assert_eq!(keys["dj.deck"], 1);
    assert_eq!(keys["dj.playing"], true);
    for k in keys.keys() {
        assert!(crate::data::valid_key(k), "{k}");
        assert!(crate::data::Whitelist::default().allows(k), "{k} is on air");
    }
    let off: BTreeMap<_, _> = NowPlaying::keys(None).into_iter().collect();
    assert_eq!(off["dj.playing"], false);
    assert!(off["dj.title"].is_null());
}

#[test]
fn a_radio_gets_artist_hyphen_title_once_the_title_is_known() {
    let mut n = np("status_master_on_air", &metadata());
    assert_eq!(
        n.stream_title().as_deref(),
        Some("Señora Bassline - Drum Machine Ballet")
    );
    n.artist = Some("  ".into());
    assert_eq!(n.stream_title().as_deref(), Some("Drum Machine Ballet"));
    n.artist = None;
    assert_eq!(n.stream_title().as_deref(), Some("Drum Machine Ballet"));
    let unknown = np("status_master_on_air", &FakeMetadata::default());
    assert_eq!(unknown.stream_title(), None, "no title, nothing to push");
}

#[test]
fn a_track_the_dbserver_can_t_name_is_unknown() {
    let n = np("status_master_on_air", &FakeMetadata::default());
    assert_eq!(n.line(), UNKNOWN);
    let keys: BTreeMap<_, _> = NowPlaying::keys(Some(&n)).into_iter().collect();
    assert_eq!(keys["dj.title"], UNKNOWN);
    assert!(has_metadata(&n.track));
    let mut t = n.track;
    t.kind = TrackType::AudioCd;
    assert!(!has_metadata(&t));
}

#[test]
fn a_track_joins_the_tracklist_after_min_play() {
    let md = metadata();
    let a = np("status_master_on_air", &md);
    let b = np("status_cdj3000_off_air", &md);
    let mut t = Tracklist::default();
    let min = 30_000;
    assert_eq!(t.observe(Some(&a), T0, min), None);
    assert_eq!(t.observe(Some(&a), T0 + 29_999, min), None);
    let first = t.observe(Some(&a), T0 + 30_000, min).unwrap();
    assert_eq!(first.at_ms, T0);
    assert_eq!(first.line(), "Señora Bassline – Drum Machine Ballet");
    assert_eq!(
        (first.rekordbox_id, first.player, first.deck),
        (0x1234, 1, 1)
    );
    // Logged once.
    assert_eq!(t.observe(Some(&a), T0 + 60_000, min), None);
    // A cue check on deck 2 for ten seconds never makes it.
    assert_eq!(t.observe(Some(&b), T0 + 61_000, min), None);
    assert_eq!(t.observe(Some(&b), T0 + 71_000, min), None);
    // Back to the first track: it's played again, a new line.
    assert_eq!(t.observe(Some(&a), T0 + 72_000, min), None);
    assert_eq!(
        t.observe(Some(&a), T0 + 102_000, min).map(|p| p.at_ms),
        Some(T0 + 72_000)
    );
    // Silence resets it.
    assert_eq!(t.observe(None, T0 + 103_000, min), None);
}

#[test]
fn the_store_keeps_each_stream_s_tracklist() {
    let dir = std::env::temp_dir().join(format!("cw-dj-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let s = Store::open(&dir).unwrap();
    assert_eq!(s.list(1).unwrap(), vec![]);
    let p = Played {
        at_ms: T0,
        deck: 1,
        title: Some("A".into()),
        artist: None,
        rekordbox_id: 5,
        player: 1,
    };
    s.add(1, &p).unwrap();
    // A torn line is skipped.
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("1.jsonl"))
        .unwrap()
        .write_all(b"{\"at_ms\":\n")
        .unwrap();
    s.add(
        1,
        &Played {
            at_ms: T0 + 1,
            ..p.clone()
        },
    )
    .unwrap();
    assert_eq!(s.list(1).unwrap().len(), 2);
    assert_eq!(s.list(2).unwrap(), vec![]);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- !id and the gate -------------------------------------------------------------------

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

fn on() -> DjConfig {
    DjConfig {
        enabled: true,
        ..Default::default()
    }
}

#[test]
fn the_gate_is_the_dj_keyword_and_never_a_bench_stream() {
    let c = on();
    assert!(c.runs_for(Some("DJ set: deep house"), "BENCH"));
    assert!(c.runs_for(Some("Friday night DJ"), "BENCH"));
    assert!(!c.runs_for(Some("DJing tips"), "BENCH"));
    assert!(!c.runs_for(Some("dj set"), "BENCH"));
    assert!(!c.runs_for(Some("BENCH: iPhone 12"), "BENCH"));
    // Both words: it's a bench stream.
    assert!(!c.runs_for(Some("BENCH + DJ"), "BENCH"));
    assert!(!c.runs_for(None, "BENCH"));
    // Off in the config: never.
    assert!(!DjConfig::default().runs_for(Some("DJ set"), "BENCH"));
}

#[test]
fn id_answers_with_the_track_and_its_bpm() {
    let md = metadata();
    let n = np("status_master_on_air", &md);
    let mut ids = Ids::default();
    let m = chat(Platform::Twitch, "ravefan", "!id what is this", &[]);
    let r = ids
        .on_chat(&on(), "BENCH", &m, Some("DJ set"), Some(&n), T0)
        .unwrap();
    assert_eq!(r.platform, Platform::Twitch);
    assert_eq!(
        r.text,
        "@ravefan now playing: Señora Bassline – Drum Machine Ballet (130 BPM)"
    );
    // Cooldown per platform; YouTube still gets one.
    let again = chat(Platform::Twitch, "other", "!ID", &[]);
    assert_eq!(
        ids.on_chat(&on(), "BENCH", &again, Some("DJ set"), Some(&n), T0 + 1000),
        Err(Quiet::Cooldown)
    );
    let yt = chat(Platform::Youtube, "yt", "!track", &[]);
    assert!(
        ids.on_chat(&on(), "BENCH", &yt, Some("DJ set"), Some(&n), T0 + 1000)
            .is_ok()
    );
    // A moderator skips it.
    let mod_ = chat(Platform::Twitch, "mod", "!song", &["moderator"]);
    assert!(
        ids.on_chat(&on(), "BENCH", &mod_, Some("DJ set"), Some(&n), T0 + 2000)
            .is_ok()
    );
    // The moderator's answer started the cooldown again; after it, anyone.
    assert_eq!(
        ids.on_chat(
            &on(),
            "BENCH",
            &again,
            Some("DJ set"),
            Some(&n),
            T0 + 21_999
        ),
        Err(Quiet::Cooldown)
    );
    assert!(
        ids.on_chat(
            &on(),
            "BENCH",
            &again,
            Some("DJ set"),
            Some(&n),
            T0 + 22_000
        )
        .is_ok()
    );
}

#[test]
fn id_stays_quiet_off_dj_streams_and_says_when_nothing_plays() {
    let mut ids = Ids::default();
    let m = chat(Platform::Twitch, "a", "!id", &[]);
    assert_eq!(
        ids.on_chat(&on(), "BENCH", &m, Some("BENCH: Switch"), None, T0),
        Err(Quiet::NotADjStream)
    );
    assert_eq!(
        ids.on_chat(&DjConfig::default(), "BENCH", &m, Some("DJ"), None, T0),
        Err(Quiet::Off)
    );
    let hi = chat(Platform::Twitch, "a", "hi !id", &[]);
    assert_eq!(
        ids.on_chat(&on(), "BENCH", &hi, Some("DJ"), None, T0),
        Err(Quiet::NotACommand)
    );
    let r = ids
        .on_chat(&on(), "BENCH", &m, Some("DJ"), None, T0)
        .unwrap();
    assert_eq!(r.text, "@a nothing's playing on the decks right now.");
}

// ---- config -----------------------------------------------------------------------------

#[test]
fn dj_config_from_toml() {
    let t: toml::Table = toml::from_str(
        r#"
        [dj]
        enabled = true
        interface = "169.254.20.5"
        mac = "a4:83:e7:01:02:03"
        player_number = 5
        "#,
    )
    .unwrap();
    let (c, problems) = DjConfig::from_config(&t);
    assert!(problems.is_empty(), "{problems:?}");
    assert!(c.enabled);
    assert_eq!(c.title_keyword, "DJ");
    assert_eq!(
        c.interface_ip().unwrap(),
        Some(Ipv4Addr::new(169, 254, 20, 5))
    );
    assert_eq!(c.mac_bytes().unwrap(), Some([0xa4, 0x83, 0xe7, 1, 2, 3]));
    assert_eq!(
        default_broadcast(Ipv4Addr::new(169, 254, 20, 5)),
        Ipv4Addr::new(169, 254, 255, 255)
    );
    assert_eq!(
        default_broadcast(Ipv4Addr::new(192, 168, 1, 50)),
        Ipv4Addr::new(192, 168, 1, 255)
    );

    let (c, _) = DjConfig::from_config(&toml::Table::new());
    assert!(!c.enabled, "off unless asked for");

    for bad in [
        "[dj]\ninterface = \"eth0\"",
        "[dj]\nmac = \"nope\"",
        "[dj]\nplayer_number = 0",
        "[dj]\nwhat = 1",
    ] {
        let t: toml::Table = toml::from_str(bad).unwrap();
        let (c, problems) = DjConfig::from_config(&t);
        assert_eq!(problems.len(), 1, "{bad}");
        assert!(!c.enabled);
    }
}

// ---- the listener -----------------------------------------------------------------------

const CDJ1: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 101);
const CDJ2: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 102);
const US: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 50);

fn keepalive_from(device: u8, ip: Ipv4Addr) -> Vec<u8> {
    let mut b = bytes("keepalive_cdj");
    b[0x24] = device;
    b[0x2c..0x30].copy_from_slice(&ip.octets());
    b
}

#[test]
fn the_listener_asks_the_source_player_then_shows_the_track() {
    let mut l = Listener::new(7, Some(US));
    assert_eq!(
        l.on_packet(50000, CDJ1, &keepalive_from(1, CDJ1), T0),
        Some(Heard::Device(
            match packets::parse(50000, &keepalive_from(1, CDJ1)) {
                Some(Packet::KeepAlive(k)) => k,
                _ => unreachable!(),
            }
        ))
    );
    // Heard before: nothing new.
    assert_eq!(l.on_packet(50000, CDJ1, &keepalive_from(1, CDJ1), T0), None);
    // Our own keep-alive coming back on the broadcast.
    let ours = packets::keepalive("castwright", 7, packets::mac_for(US), US);
    assert_eq!(l.on_packet(50000, US, &ours, T0), None);
    // Nothing playing yet.
    assert_eq!(l.tick(T0), Step::default());

    l.on_packet(50002, CDJ1, &bytes("status_master_on_air"), T0);
    let step = l.tick(T0);
    assert!(step.hold);
    let ask = step.lookup.unwrap();
    assert_eq!(ask.ip, CDJ1);
    assert_eq!(ask.track.id, 0x1234);
    // Player 1 is on the network, so ask as 2.
    assert_eq!(ask.asking, 2);
    // Asked once: the next tick holds without asking again.
    assert_eq!(
        l.tick(T0 + 1000),
        Step {
            hold: true,
            ..Default::default()
        }
    );

    let md = metadata();
    l.metadata(ask.track, md.lookup(&ask.track, ask.ip, ask.asking));
    let step = l.tick(T0 + 2000);
    assert!(!step.hold && step.lookup.is_none());
    assert_eq!(
        step.now_playing.unwrap().line(),
        "Señora Bassline – Drum Machine Ballet"
    );
}

#[test]
fn a_failed_lookup_is_unknown_and_not_asked_again() {
    let mut l = Listener::new(7, Some(US));
    l.on_packet(50000, CDJ1, &keepalive_from(1, CDJ1), T0);
    l.on_packet(50002, CDJ1, &bytes("status_master_on_air"), T0);
    let ask = l.tick(T0).lookup.unwrap();
    l.metadata(ask.track, Err("connection refused".into()));
    let step = l.tick(T0 + 1000);
    assert_eq!(step.lookup, None);
    assert_eq!(step.now_playing.unwrap().line(), UNKNOWN);
}

#[test]
fn with_no_keep_alive_from_the_source_player_there_s_nowhere_to_ask() {
    // Deck 2 plays from player 3's SD, and player 3 hasn't announced itself.
    let mut l = Listener::new(7, Some(US));
    l.on_packet(50000, CDJ2, &keepalive_from(2, CDJ2), T0);
    l.on_packet(
        50002,
        CDJ2,
        &status_with("status_cdj3000_off_air", 2, ON),
        T0,
    );
    let step = l.tick(T0);
    assert_eq!(step.lookup, None);
    assert_eq!(step.now_playing.unwrap().deck, 2);
}

#[test]
fn a_clash_on_our_player_number_is_reported() {
    let mut l = Listener::new(2, Some(US));
    assert_eq!(
        l.on_packet(50000, CDJ2, &keepalive_from(2, CDJ2), T0),
        Some(Heard::Clash(CDJ2))
    );
}

#[test]
fn the_listener_follows_the_master_across_decks() {
    let mut l = Listener::new(7, Some(US));
    let md = metadata();
    for (d, ip) in [(1, CDJ1), (2, CDJ2), (3, Ipv4Addr::new(192, 168, 1, 103))] {
        l.on_packet(50000, ip, &keepalive_from(d, ip), T0);
    }
    l.on_packet(
        50002,
        CDJ1,
        &status_with("status_master_on_air", 1, MASTER_ON),
        T0,
    );
    l.on_packet(
        50002,
        CDJ2,
        &status_with("status_cdj3000_off_air", 2, ON),
        T0,
    );
    let ask = l.tick(T0).lookup.unwrap();
    l.metadata(ask.track, md.lookup(&ask.track, ask.ip, ask.asking));
    assert_eq!(l.tick(T0).now_playing.unwrap().deck, 1);
    // The DJ hands master to deck 2.
    l.on_packet(
        50002,
        CDJ1,
        &status_with("status_master_on_air", 1, ON),
        T0 + 500,
    );
    l.on_packet(
        50002,
        CDJ2,
        &status_with("status_cdj3000_off_air", 2, MASTER_ON),
        T0 + 500,
    );
    let ask = l.tick(T0 + 1000).lookup.unwrap();
    assert_eq!(
        (ask.track.player, ask.track.id, ask.ip.octets()[3]),
        (3, 77, 103)
    );
    l.metadata(ask.track, md.lookup(&ask.track, ask.ip, ask.asking));
    let n = l.tick(T0 + 1000).now_playing.unwrap();
    assert_eq!(
        (n.deck, n.line().as_str()),
        (2, "The Subs – Low End Theory")
    );
    // Deck 2's player goes quiet: back to deck 1, from the cache.
    l.on_packet(
        50002,
        CDJ1,
        &status_with("status_master_on_air", 1, ON),
        T0 + 6000,
    );
    assert_eq!(l.tick(T0 + 6000).now_playing.unwrap().deck, 1);
}

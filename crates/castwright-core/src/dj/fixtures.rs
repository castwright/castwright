// SPDX-License-Identifier: AGPL-3.0-or-later
//! Packet fixtures for DJ streams (#685), in `fixtures/*.hex`: hex bytes, 16 to a line, with
//! `#` lines saying what each packet is and which fields it sets.
//!
//! They're written from the documented layouts (Deep Symmetry's `startup.html`, `beats.html`,
//! `vcdj.html` and `track_metadata.html`), not captured off real players: there were no CDJs
//! to capture from. Replace them with captures (Wireshark, "Export Packet Bytes") when there
//! are; the tests read any packet of the same type.

/// A fixture's bytes.
pub fn bytes(name: &str) -> Vec<u8> {
    let text = match name {
        "keepalive_cdj" => include_str!("fixtures/keepalive_cdj.hex"),
        "keepalive_djm" => include_str!("fixtures/keepalive_djm.hex"),
        "beat" => include_str!("fixtures/beat.hex"),
        "status_master_on_air" => include_str!("fixtures/status_master_on_air.hex"),
        "status_cdj3000_off_air" => include_str!("fixtures/status_cdj3000_off_air.hex"),
        "status_paused_on_air" => include_str!("fixtures/status_paused_on_air.hex"),
        "status_empty" => include_str!("fixtures/status_empty.hex"),
        "db_setup_answer" => include_str!("fixtures/db_setup_answer.hex"),
        "db_available" => include_str!("fixtures/db_available.hex"),
        "db_render" => include_str!("fixtures/db_render.hex"),
        other => panic!("no fixture {other}"),
    };
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(|h| u8::from_str_radix(h, 16).unwrap())
        .collect()
}

/// A status fixture with its flags byte (`0x89`) and device (`0x21`, `0x24`) changed.
pub fn status_with(name: &str, device: u8, flags: u8) -> Vec<u8> {
    let mut b = bytes(name);
    b[0x21] = device;
    b[0x24] = device;
    b[0x89] = flags;
    b
}

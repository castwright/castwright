// SPDX-License-Identifier: AGPL-3.0-or-later
//! `mevo-ctl`: a Mevo's controls from a shell, as `v4l2-ctl` is for a webcam
//! (castwright/castwright#444).
//!
//! ```text
//! mevo-ctl status                     every Mevo on the LAN, from mDNS (doesn't connect)
//! mevo-ctl list <host>                its controls and their values
//! mevo-ctl set <host> zoom=150 ...    set some; names and values as `list` shows them
//! ```
//!
//! `list` and `set` take the camera's one controller slot for a moment, and refuse while the
//! Mevo app holds it.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use castwright_core::device_controls::{Control, ControlKind};
use castwright_mevo::Mevo;
use castwright_mevo::status::Watcher;

fn usage() -> ExitCode {
    eprintln!("usage: mevo-ctl status | list <host> | set <host> <control>=<value>...");
    ExitCode::from(2)
}

fn show(c: &Control) -> String {
    let v = match (c.value, c.decimals) {
        (None, _) => "-".to_string(),
        (Some(v), Some(d)) => format!("{:.*}", usize::from(d), v as f64 / 10f64.powi(i32::from(d))),
        (Some(v), None) => v.to_string(),
    };
    let unit = c
        .unit
        .as_deref()
        .map(|u| format!(" {u}"))
        .unwrap_or_default();
    let range = match &c.kind {
        ControlKind::Int { min, max, .. } => format!("{min}..{max}"),
        ControlKind::Bool => "0/1".into(),
        ControlKind::Menu { options } => options
            .iter()
            .map(|o| format!("{}={}", o.value, o.label))
            .collect::<Vec<_>>()
            .join(" "),
        ControlKind::Button => "button".into(),
    };
    let mut flags = Vec::new();
    if c.read_only {
        flags.push("read-only");
    }
    if c.inactive {
        flags.push("inactive");
    }
    let flags = if flags.is_empty() {
        String::new()
    } else {
        format!("  [{}]", flags.join(", "))
    };
    format!("{:<22} {:>8}{unit:<4}  {range}{flags}", c.id, v)
}

/// Waits for `host`'s announcement (up to [`WAIT`]), so `busy` is known before connecting.
/// A camera can take a few seconds to answer the first query.
fn watcher(host: &str) -> Arc<Watcher> {
    let w = Watcher::start(Box::new(|_, _| {})).unwrap_or_else(|e| {
        eprintln!("mDNS unavailable ({e}); not checking whether the Mevo app holds the camera");
        Watcher::none()
    });
    let until = std::time::Instant::now() + WAIT;
    while w.at(host).is_none() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    if w.at(host).is_none() {
        eprintln!(
            "{host} didn't announce itself in {} s; not checking whether the Mevo app holds it",
            WAIT.as_secs()
        );
    }
    Arc::new(w)
}

/// How long to listen for announcements.
const WAIT: Duration = Duration::from_secs(8);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("status") => {
            let seen = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
            let s = seen.clone();
            let _w = Watcher::start(Box::new(move |st, _| {
                s.lock().unwrap().insert(st.instance.clone(), st.clone());
            }));
            std::thread::sleep(WAIT);
            let seen = seen.lock().unwrap();
            if seen.is_empty() {
                eprintln!("no Mevo announced itself in {} s", WAIT.as_secs());
                return ExitCode::FAILURE;
            }
            for st in seen.values() {
                let ips: Vec<String> = st.addresses.iter().map(ToString::to_string).collect();
                println!(
                    "{} ({}) at {}: {}",
                    st.instance,
                    st.name().unwrap_or("?"),
                    ips.join(", "),
                    st.summary()
                );
            }
            ExitCode::SUCCESS
        }
        Some("list") if args.len() == 2 => {
            let m = Mevo::new(watcher(&args[1]));
            match m.list(&args[1]) {
                Ok(controls) => {
                    for c in &controls {
                        println!("{}", show(c));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("set") if args.len() >= 3 => {
            let mut values = BTreeMap::new();
            for kv in &args[2..] {
                let Some((k, v)) = kv.split_once('=') else {
                    return usage();
                };
                let Ok(v) = v.parse::<i64>() else {
                    eprintln!(
                        "{k}: values are whole numbers as `list` shows them (tenths where it shows a decimal)"
                    );
                    return ExitCode::from(2);
                };
                values.insert(k.to_string(), v);
            }
            let m = Mevo::new(watcher(&args[1]));
            match m.set(&args[1], &values, true) {
                Ok(a) => {
                    for c in a.controls.iter().filter(|c| values.contains_key(&c.id)) {
                        println!("{}", show(c));
                    }
                    for s in &a.skipped {
                        eprintln!("not applied: {}: {}", s.id, s.reason);
                    }
                    if a.skipped.is_empty() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => usage(),
    }
}

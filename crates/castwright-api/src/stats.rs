// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GET /stats` (WS `stats.get`, and a `stats` event every second): what a Stats dock shows,
//! in the shape OBS's Stats dock has, built from `/status` (castwright/castwright#266).
//!
//! ```text
//! {
//!   "since_ms": 61000,                // since the counters were last reset (or the engine started)
//!   "outputs": [{"id": "twitch", "name": "Twitch", "kind": "stream", "state": "live",
//!                "kbps": 6012, "bytes": 45123456, "frames_sent": 3600, "frames_dropped": 4,
//!                "dropped_percent": 0.1, "backlog_ms": 0, "congested": false},
//!               {"id": "rec", "kind": "recording", "kbps": 12000, "bytes": …, "disk_free_mib": 81234, …}],
//!   "encoders": [{"id": "encoder:main", "name": "main encoder", "encoder": "vah264enc",
//!                 "hardware": true, "state": "live", "frames_in": 3604,
//!                 "frames_skipped": 0, "skipped_percent": 0.0, "bitrate_kbps": 4500,
//!                 "fps": 30}],             // what it encodes at: never over the canvas's fps
//!   "render": {"fps": 60.0, "frames_rendered": 3660, "frames_missed": 0,
//!              "missed_percent": 0.0, "render_ms": 2.4},
//!   "engine": {"cpu_percent": 41.5, "memory_mib": 412, "heap_in_use_mib": 60,
//!              "heap_free_mib": 250, "fps": 60.0, "disk_free_mib": 81234},
//!   "audio": {"latency_ms": 75.0, "strip_buffered_ms": 10.0, "mix_latency_ms": 30.0,
//!             "program_buffered_ms": 10.0, "strip_trimmed_ms": 0.0, "program_trimmed_ms": 1.0}
//! }
//! ```
//!
//! Counts are this session's: `POST /stats/reset` (WS `stats.reset`) zeroes them by keeping a
//! baseline here. The units' own counters run on untouched, so `/status` and obs-websocket
//! see whole-run numbers. A value the engine doesn't measure (yet, or on this platform) is
//! `null`. Units that aren't running report `"state": "stopped"` and no rates.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{Value, json};

use crate::{AppState, Catalog};

/// The counters a reset zeroes: they only ever count up while a unit lives.
const COUNTERS: &[&str] = &[
    "bytes_sent",
    "bytes_written",
    "frames_sent",
    "frames_dropped",
    "frames_in",
    "frames_skipped",
    "frames_rendered",
    "frames_missed",
];

/// Each unit's counters at the last reset.
#[derive(Debug, Default)]
pub(crate) struct Baseline {
    at: Option<Instant>,
    counters: BTreeMap<String, BTreeMap<&'static str, f64>>,
}

impl Baseline {
    fn take(status: &Value) -> Self {
        let counters = status["units"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, u)| {
                let c = COUNTERS
                    .iter()
                    .filter_map(|&k| Some((k, u[k].as_f64()?)))
                    .collect();
                (id.clone(), c)
            })
            .collect();
        Self {
            at: Some(Instant::now()),
            counters,
        }
    }

    /// `unit`'s `key` since the reset. A count below its baseline means the unit was made
    /// again (its counter started over), so it counts from zero.
    fn since(&self, id: &str, unit: &Value, key: &str) -> Option<f64> {
        let now = unit[key].as_f64()?;
        let base = self
            .counters
            .get(id)
            .and_then(|c| c.get(key))
            .copied()
            .unwrap_or(0.0);
        Some(if now >= base { now - base } else { now })
    }
}

/// Whether an encoder element runs on dedicated hardware rather than the CPU.
pub fn is_hardware_encoder(element: &str) -> bool {
    ["va", "vt", "nv", "qsv", "amf", "mpp", "v4l2"]
        .iter()
        .any(|p| element.starts_with(p))
}

/// `part` of `whole` in percent, to a tenth; 0 of nothing is 0 %.
fn percent(part: Option<f64>, whole: Option<f64>) -> Value {
    match (part, whole) {
        (Some(p), Some(w)) if w > 0.0 => json!((p / w * 1000.0).round() / 10.0),
        (Some(_), Some(_)) => json!(0.0),
        _ => Value::Null,
    }
}

fn num(v: Option<f64>) -> Value {
    v.map_or(Value::Null, |n| json!(n))
}

/// The Stats document from a `/status` document.
pub(crate) fn build(status: &Value, catalog: &Catalog, base: &Baseline) -> Value {
    let units = &status["units"];
    let state = |id: &str| units[id]["state"].as_str().unwrap_or("stopped").to_string();
    let count = |id: &str, key: &str| base.since(id, &units[id], key);
    let metric = |id: &str, key: &str| units[id][key].as_f64();

    let outputs: Vec<Value> = catalog
        .units
        .iter()
        .filter(|u| matches!(u.role, "output" | "recording"))
        .map(|u| {
            let id = u.id.as_str();
            if u.role == "recording" {
                json!({
                    "id": id, "name": u.name, "kind": "recording", "state": state(id),
                    "kbps": num(metric(id, "kbps")),
                    "bytes": num(count(id, "bytes_written")),
                    "disk_free_mib": num(metric(id, "disk_free_mib")),
                })
            } else {
                let (sent, dropped) = (count(id, "frames_sent"), count(id, "frames_dropped"));
                json!({
                    "id": id, "name": u.name, "kind": "stream", "state": state(id),
                    "kbps": num(metric(id, "kbps")),
                    "bytes": num(count(id, "bytes_sent")),
                    "frames_sent": num(sent),
                    "frames_dropped": num(dropped),
                    "dropped_percent": percent(dropped, sent.zip(dropped).map(|(s, d)| s + d)),
                    "backlog_ms": num(metric(id, "backlog_ms")),
                    // Live but its backlog is building: a slow uplink, not an outage (#608).
                    "congested": units[id]["link"].as_str().map(|l| l == "congested"),
                })
            }
        })
        .collect();

    // Stream encoders, and recordings that encode for themselves.
    let encoders: Vec<Value> = catalog
        .units
        .iter()
        .filter(|u| {
            u.role == "encoder" || (u.role == "recording" && units[&u.id]["encoder"].is_string())
        })
        .map(|u| {
            let id = u.id.as_str();
            let element = units[id]["encoder"].as_str();
            let (pushed, skipped) = (count(id, "frames_in"), count(id, "frames_skipped"));
            json!({
                "id": id, "name": u.name, "state": state(id),
                "encoder": element,
                "hardware": element.map(is_hardware_encoder),
                "frames_in": num(pushed),
                "frames_skipped": num(skipped),
                "skipped_percent": percent(skipped, pushed),
                // Below the configured rate while an adaptive encode rides out a slow uplink.
                "bitrate_kbps": num(metric(id, "bitrate_kbps")),
                // What it encodes at: capped at the canvas's rate whatever the config asks (#636).
                "fps": num(metric(id, "fps")),
            })
        })
        .collect();

    let (rendered, missed) = (
        count("program", "frames_rendered"),
        count("program", "frames_missed"),
    );
    let fps = metric("program", "fps");
    let stats = &status["stats"];
    // The least free space among the folders being recorded to.
    let disk = outputs
        .iter()
        .filter_map(|o| o["disk_free_mib"].as_f64())
        .reduce(f64::min);
    json!({
        "since_ms": base.at.map(|t| t.elapsed().as_millis() as u64),
        "outputs": outputs,
        "encoders": encoders,
        "render": {
            "fps": num(fps),
            "frames_rendered": num(rendered),
            "frames_missed": num(missed),
            "missed_percent": percent(missed, rendered.zip(missed).map(|(r, m)| r + m)),
            "render_ms": num(metric("program", "render_ms")),
        },
        "engine": {
            "cpu_percent": num(stats["cpu_percent"].as_f64()),
            "memory_mib": num(stats["memory_mib"].as_f64()),
            // Linux (glibc) only: what the heap's allocations hold, and what it holds free.
            "heap_in_use_mib": num(stats["heap_in_use_mib"].as_f64()),
            "heap_free_mib": num(stats["heap_free_mib"].as_f64()),
            "fps": num(fps),
            "disk_free_mib": num(disk),
        },
        // How late audio reaches the encoders (#615): from a source's audio arriving to the
        // encoder taking it, for the slowest strip; what waits in the strips' channels (the
        // most any holds) and in Program's; and how long the mix waits for its strips. Plus
        // everything trimmed from those channels since they started: on a steady run, how
        // fast that grows is the clock drift between the pipelines.
        "audio": {
            "latency_ms": num(metric("mixer", "audio_latency_ms")),
            "strip_buffered_ms": num(metric("mixer", "strip_audio_ms")),
            "mix_latency_ms": num(metric("mixer", "mix_latency_ms")),
            "program_buffered_ms": num(metric("mixer", "program_audio_ms")),
            "strip_trimmed_ms": num(metric("mixer", "strip_trimmed_ms")),
            "program_trimmed_ms": num(metric("mixer", "program_trimmed_ms")),
        },
    })
}

impl AppState {
    /// This session's stats (since the last reset).
    pub(crate) fn stats(&self) -> Value {
        let base = self.stats_base.lock().unwrap();
        let mut v = build(&self.status(), &self.live_catalog(), &base);
        if base.at.is_none() {
            v["since_ms"] = json!(self.started.elapsed().as_millis() as u64);
        }
        v
    }

    /// Whole-run stats, for obs-websocket: no baseline.
    pub(crate) fn stats_whole_run(&self) -> Value {
        build(&self.status(), &self.live_catalog(), &Baseline::default())
    }

    /// Zero the session counters; replies with the stats from now.
    pub(crate) fn stats_reset(&self) -> Value {
        *self.stats_base.lock().unwrap() = Baseline::take(&self.status());
        let v = self.stats();
        self.emit("stats", v.clone());
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CatalogUnit;

    fn catalog() -> Catalog {
        let unit = |id: &str, name: &str, role| CatalogUnit {
            id: id.into(),
            name: name.into(),
            role,
        };
        Catalog {
            plugin_sources: Vec::new(),
            scenes: vec![],
            units: vec![
                unit("program", "Program", "core"),
                unit("cam", "Camera", "source"),
                unit("encoder:main", "main encoder", "encoder"),
                unit("twitch", "Twitch", "output"),
                unit("youtube", "YouTube", "output"),
                unit("rec", "Recording", "recording"),
            ],
        }
    }

    fn status(scale: f64) -> Value {
        json!({
            "units": {
                "program": {"state": "live", "fps": 60.0, "frames_rendered": 1000.0 * scale,
                            "frames_missed": 10.0 * scale, "render_ms": 2.5},
                "encoder:main": {"state": "live", "encoder": "vah264enc",
                                 "frames_in": 1000.0 * scale, "frames_skipped": 5.0 * scale,
                                 "bitrate_kbps": 3000.0, "fps": 30.0},
                "twitch": {"state": "live", "kbps": 6000.0, "backlog_ms": 0.0, "link": "congested",
                           "bytes_sent": 1e6 * scale, "frames_sent": 990.0 * scale,
                           "frames_dropped": 10.0 * scale},
                "rec": {"state": "live", "encoder": "x264enc", "kbps": 12000.0,
                        "bytes_written": 2e6 * scale, "disk_free_mib": 5000.0,
                        "frames_in": 100.0 * scale, "frames_skipped": 0.0},
            },
            "stats": {"cpu_percent": 41.5, "memory_mib": 412, "heap_in_use_mib": 60,
                      "heap_free_mib": 250},
        })
    }

    #[test]
    fn stats_group_outputs_encoders_render_and_engine() {
        let s = build(&status(1.0), &catalog(), &Baseline::default());
        assert_eq!(s["since_ms"], Value::Null);
        let twitch = &s["outputs"][0];
        assert_eq!(twitch["kind"], "stream");
        assert_eq!(twitch["kbps"], 6000.0);
        assert_eq!(twitch["bytes"], 1e6);
        assert_eq!(twitch["dropped_percent"], 1.0, "10 of 1000");
        assert_eq!(twitch["congested"], true);
        // An output that isn't running yet: listed, stopped, no numbers.
        let yt = &s["outputs"][1];
        assert_eq!(
            (yt["name"].as_str(), yt["state"].as_str()),
            (Some("YouTube"), Some("stopped"))
        );
        assert_eq!(yt["kbps"], Value::Null);
        assert_eq!(yt["dropped_percent"], Value::Null);
        assert_eq!(yt["congested"], Value::Null);
        let rec = &s["outputs"][2];
        assert_eq!(rec["kind"], "recording");
        assert_eq!(rec["bytes"], 2e6);
        // Encoders: the stream's, and the recording's own.
        assert_eq!(s["encoders"].as_array().unwrap().len(), 2);
        let enc = &s["encoders"][0];
        assert_eq!(enc["encoder"], "vah264enc");
        assert_eq!(enc["hardware"], true);
        assert_eq!(enc["skipped_percent"], 0.5);
        assert_eq!(enc["bitrate_kbps"], 3000.0, "stepped down from its target");
        assert_eq!(enc["fps"], 30.0, "what it encodes at");
        assert_eq!(s["encoders"][1]["hardware"], false);
        assert_eq!(s["render"]["missed_percent"], 1.0, "10 of 1010, to a tenth");
        assert_eq!(s["render"]["render_ms"], 2.5);
        assert_eq!(s["engine"]["cpu_percent"], 41.5);
        assert_eq!(s["engine"]["memory_mib"], 412.0);
        assert_eq!(s["engine"]["heap_in_use_mib"], 60.0);
        assert_eq!(s["engine"]["heap_free_mib"], 250.0);
        assert_eq!(s["engine"]["fps"], 60.0);
        assert_eq!(s["engine"]["disk_free_mib"], 5000.0);
    }

    #[test]
    fn a_reset_counts_from_its_baseline() {
        let base = Baseline::take(&status(1.0));
        let s = build(&status(3.0), &catalog(), &base);
        let twitch = &s["outputs"][0];
        assert_eq!(twitch["bytes"], 2e6);
        assert_eq!(twitch["frames_dropped"], 20.0);
        assert_eq!(twitch["kbps"], 6000.0, "rates aren't counters");
        assert_eq!(s["encoders"][0]["frames_skipped"], 10.0);
        assert_eq!(s["render"]["frames_rendered"], 2000.0);
        assert!(s["since_ms"].is_u64());
        // A unit made again counts from zero rather than going negative.
        let s = build(&status(0.5), &catalog(), &base);
        assert_eq!(s["outputs"][0]["bytes"], 5e5);
    }

    #[test]
    fn audio_latency_comes_from_the_mixer() {
        let mut st = status(1.0);
        let s = build(&st, &catalog(), &Baseline::default());
        assert_eq!(
            s["audio"]["latency_ms"],
            Value::Null,
            "no mixer, no reading"
        );
        st["units"]["mixer"] = json!({"state": "live", "audio_latency_ms": 75.0,
            "strip_audio_ms": 10.0, "mix_latency_ms": 30.0, "program_audio_ms": 15.0,
            "strip_trimmed_ms": 2.5, "program_trimmed_ms": 150.0});
        let s = build(&st, &catalog(), &Baseline::default());
        assert_eq!(s["audio"]["latency_ms"], 75.0);
        assert_eq!(s["audio"]["strip_buffered_ms"], 10.0);
        assert_eq!(s["audio"]["mix_latency_ms"], 30.0);
        assert_eq!(s["audio"]["program_buffered_ms"], 15.0);
        assert_eq!(s["audio"]["strip_trimmed_ms"], 2.5);
        assert_eq!(s["audio"]["program_trimmed_ms"], 150.0);
    }

    #[test]
    fn hardware_encoders_are_told_apart() {
        for hw in [
            "vah264enc",
            "vtenc_h264_hw",
            "nvh264enc",
            "qsvh264enc",
            "v4l2h264enc",
        ] {
            assert!(is_hardware_encoder(hw), "{hw}");
        }
        for sw in ["x264enc", "x265enc", "openh264enc", "svtav1enc"] {
            assert!(!is_hardware_encoder(sw), "{sw}");
        }
    }
}

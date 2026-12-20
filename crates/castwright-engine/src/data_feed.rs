// SPDX-License-Identifier: AGPL-3.0-or-later
//! benchhud's live feeds into the data channel (§2.12, R15). benchhud already serves each
//! browser-source panel's data as Server-Sent Events on loopback; Castwright reads them
//! unchanged and turns each payload into keys:
//!
//! - `/events/meter` → `psu.voltage`, `psu.current`, `psu.power`, `psu.max_current`, `dmm.mode`,
//!   `dmm.value`, `dmm.unit` (benchhud's own formatted strings, so they read as the dock does);
//! - `/events/job` → `job.id`, `job.device`, `job.board_id`, `job.status`, `job.external_ref`
//!   and `job.selected`: the job card's whitelisted fields, picked again here so a field
//!   benchhud adds later doesn't arrive by accident. `job.fault` (#686, the bench's one-line
//!   fault) is taken when the payload has a `fault`; benchhud doesn't send one yet, so it's
//!   usually set over the API, and cleared here when the selected job changes;
//! - `/events/nowplaying` → `nowplaying.visible`, `.label`, `.title`, `.artist`, `.playing`
//!   and `.art` (an absolute URL).
//!
//! `benchhud.<topic>` says whether each feed is connected. A dropped feed is reopened with
//! backoff, and its values stay as they were last heard.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use castwright_core::data::DataStore;
use serde_json::{Value, json};
use tracing::{info, warn};

/// The feeds read, by benchhud's panel name.
pub const TOPICS: &[&str] = &["meter", "job", "nowplaying"];

/// The job fields that may arrive: benchhud's own on-air whitelist (`JOB_FIELDS`).
const JOB_FIELDS: &[&str] = &["id", "device", "board_id", "status", "external_ref"];

/// benchhud's heartbeat comes every 15 s; a feed silent for longer than this is dead.
const READ_TIMEOUT: Duration = Duration::from_secs(40);

/// The keys and values one payload from `topic` sets. `base` resolves relative URLs.
pub fn keys_for(topic: &str, payload: &Value, base: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut put = |k: &str, v: Value| out.push((k.to_string(), v));
    match topic {
        "meter" => {
            let r = &payload["readout"];
            for (field, key) in [
                ("voltage", "psu.voltage"),
                ("current", "psu.current"),
                ("power", "psu.power"),
                ("max_current", "psu.max_current"),
                ("dmm_mode", "dmm.mode"),
                ("dmm_value", "dmm.value"),
                ("dmm_unit", "dmm.unit"),
            ] {
                if let Some(v) = r.get(field) {
                    put(key, v.clone());
                }
            }
        }
        "job" => {
            let job = &payload["job"];
            put("job.selected", json!(job.is_object()));
            for f in JOB_FIELDS {
                put(
                    &format!("job.{f}"),
                    job.get(*f).cloned().unwrap_or(Value::Null),
                );
            }
            if let Some(fault) = job.get("fault") {
                put("job.fault", fault.clone());
            }
        }
        "nowplaying" => {
            let visible = payload["visible"].as_bool().unwrap_or(false);
            put("nowplaying.visible", json!(visible));
            put("nowplaying.label", payload["label"].clone());
            for f in ["title", "artist", "playing"] {
                put(
                    &format!("nowplaying.{f}"),
                    if visible {
                        payload[f].clone()
                    } else {
                        Value::Null
                    },
                );
            }
            let art = match payload["art"].as_str() {
                Some(path) if visible && path.starts_with('/') => {
                    json!(format!("{}{path}", base.trim_end_matches('/')))
                }
                _ => Value::Null,
            };
            put("nowplaying.art", art);
        }
        _ => {}
    }
    out
}

/// A job payload's keys, plus clearing `job.fault` when the job isn't the one `prev_id` named
/// and the payload brought no fault of its own: a fault set over the API belongs to its job.
pub fn job_keys(payload: &Value, prev_id: Option<&Value>) -> Vec<(String, Value)> {
    let mut keys = keys_for("job", payload, "");
    let id = keys
        .iter()
        .find(|(k, _)| k == "job.id")
        .map(|(_, v)| v.clone())
        .unwrap_or(Value::Null);
    let has_fault = keys.iter().any(|(k, _)| k == "job.fault");
    if !has_fault && (id.is_null() || prev_id != Some(&id)) {
        keys.push(("job.fault".into(), Value::Null));
    }
    keys
}

/// Server-Sent Events, a line at a time: hands back each event's data once its blank line
/// arrives. Comments (`: ping`) and named events (`event: build`) are ignored.
#[derive(Default)]
pub struct SseParser {
    data: Vec<String>,
    named: bool,
}

impl SseParser {
    pub fn line(&mut self, line: &str) -> Option<String> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            let named = std::mem::take(&mut self.named);
            let data = std::mem::take(&mut self.data);
            return (!named && !data.is_empty()).then(|| data.join("\n"));
        }
        if let Some(rest) = line.strip_prefix("data:") {
            self.data
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if line.starts_with("event:") {
            self.named = true;
        }
        None
    }
}

/// `http://host:port` → (`host:port`, the base without a trailing slash).
fn parse_base(base: &str) -> Result<String, String> {
    let rest = base
        .strip_prefix("http://")
        .ok_or("benchhud's address must start with http:// (it serves loopback only)")?;
    let host = rest.trim_end_matches('/');
    if host.is_empty() || host.contains('/') {
        return Err("benchhud's address is http://host:port, with no path".into());
    }
    Ok(host.to_string())
}

/// Read one topic's feed until it ends or fails, setting keys as payloads arrive.
/// `connected` is set once the feed's headers are in.
fn read_feed(
    host: &str,
    base: &str,
    topic: &str,
    store: &DataStore,
    connected: &mut bool,
) -> Result<(), String> {
    let addr = host
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    let mut sock =
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|e| e.to_string())?;
    // benchhud checks Host against its own address (it refuses DNS-rebinding names).
    // One write: `write!` straight to a socket sends each piece of the format as its own segment.
    let req = format!(
        "GET /events/{topic} HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut r = BufReader::new(sock);
    let mut line = String::new();
    r.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.split_whitespace().nth(1).is_none_or(|c| c != "200") {
        return Err(format!("answered {}", line.trim()));
    }
    loop {
        line.clear();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("closed before its headers ended".into());
        }
        if line.trim().is_empty() {
            break;
        }
        if line
            .to_ascii_lowercase()
            .starts_with("transfer-encoding: chunked")
        {
            return Err("sent a chunked stream, which this reader doesn't take".into());
        }
    }
    *connected = true;
    let _ = store.set(&format!("benchhud.{topic}"), json!(true), "benchhud");
    info!(topic, "benchhud feed connected");
    let mut sse = SseParser::default();
    loop {
        line.clear();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("closed".into());
        }
        let Some(data) = sse.line(&line) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let keys = if topic == "job" {
            job_keys(&payload, store.get("job.id").map(|e| e.value).as_ref())
        } else {
            keys_for(topic, &payload, base)
        };
        for (k, v) in keys {
            if let Err(e) = store.set(&k, v, "benchhud") {
                warn!(key = k, "benchhud value refused: {e}");
            }
        }
    }
}

/// Read benchhud's feeds at `base` into `store`, each on its own thread, forever.
pub fn spawn(base: &str, store: Arc<DataStore>) -> Result<(), String> {
    let host = parse_base(base)?;
    let base = base.trim_end_matches('/').to_string();
    for topic in TOPICS {
        let (host, base, store) = (host.clone(), base.clone(), store.clone());
        std::thread::Builder::new()
            .name(format!("cw-benchhud-{topic}"))
            .spawn(move || {
                let mut backoff = Duration::from_secs(1);
                let mut said = false;
                loop {
                    let mut connected = false;
                    let e = read_feed(&host, &base, topic, &store, &mut connected).unwrap_err();
                    let _ = store.set(&format!("benchhud.{topic}"), json!(false), "benchhud");
                    if connected {
                        // A feed that worked starts its outage afresh.
                        backoff = Duration::from_secs(1);
                        said = false;
                    }
                    // Say so once per outage, not on every retry.
                    if !said {
                        warn!(topic, "benchhud feed unavailable ({e}); retrying");
                        said = true;
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(8));
                }
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meter_payload_becomes_psu_and_dmm_keys() {
        let p = json!({"readout": {"voltage": "12.00 V", "current": "0.512 A", "power": "6.14 W",
            "max_current": "1.000 A", "dmm_mode": "DCV", "dmm_value": "3.301", "dmm_unit": "V"},
            "colours": {"voltage": {"line": "#fff"}}});
        let keys = keys_for("meter", &p, "http://127.0.0.1:8780");
        assert!(keys.contains(&("psu.power".into(), json!("6.14 W"))));
        assert!(keys.contains(&("dmm.unit".into(), json!("V"))));
        assert_eq!(keys.len(), 7, "colours stay out");
    }

    #[test]
    fn only_the_job_cards_whitelisted_fields_arrive() {
        let p = json!({"job": {"id": 42, "device": "iPhone 12", "board_id": "820-02020",
            "status": "repairing", "external_ref": "T-9", "customer": "Jo Bloggs",
            "serial": "F17XYZ", "symptoms": "won't charge"}});
        let keys = keys_for("job", &p, "");
        let names: Vec<&str> = keys.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "job.selected",
                "job.id",
                "job.device",
                "job.board_id",
                "job.status",
                "job.external_ref"
            ]
        );
        assert!(!format!("{keys:?}").contains("Jo Bloggs"));
        let none = keys_for("job", &json!({"job": null}), "");
        assert!(none.contains(&("job.selected".into(), json!(false))));
        assert!(none.contains(&("job.device".into(), Value::Null)));
    }

    #[test]
    fn a_fault_belongs_to_its_job() {
        let p = json!({"job": {"id": 42, "device": "iPhone 12", "status": "open"}});
        // The same job again: a fault set over the API stays.
        let keys = job_keys(&p, Some(&json!(42)));
        assert!(!keys.iter().any(|(k, _)| k == "job.fault"), "{keys:?}");
        // Another job, or none: it's cleared.
        let keys = job_keys(&p, Some(&json!(41)));
        assert!(keys.contains(&("job.fault".into(), Value::Null)));
        let keys = job_keys(&json!({"job": null}), Some(&json!(42)));
        assert!(keys.contains(&("job.fault".into(), Value::Null)));
        // A fault benchhud sends is taken as it is.
        let p = json!({"job": {"id": 43, "device": "Switch", "fault": "No HDMI"}});
        let keys = job_keys(&p, Some(&json!(42)));
        assert!(keys.contains(&("job.fault".into(), json!("No HDMI"))));
        assert_eq!(keys.iter().filter(|(k, _)| k == "job.fault").count(), 1);
    }

    #[test]
    fn now_playing_resolves_its_art_and_clears_when_hidden() {
        let p = json!({"visible": true, "label": "Now playing", "title": "Song", "artist": "Band",
            "art": "/panel/nowplaying/art?v=3", "playing": true});
        let keys = keys_for("nowplaying", &p, "http://127.0.0.1:8780/");
        assert!(keys.contains(&(
            "nowplaying.art".into(),
            json!("http://127.0.0.1:8780/panel/nowplaying/art?v=3")
        )));
        assert!(keys.contains(&("nowplaying.title".into(), json!("Song"))));
        let hidden = keys_for(
            "nowplaying",
            &json!({"visible": false, "label": "Now playing"}),
            "",
        );
        assert!(hidden.contains(&("nowplaying.title".into(), Value::Null)));
        assert!(hidden.contains(&("nowplaying.art".into(), Value::Null)));
    }

    #[test]
    fn sse_events_come_out_whole_and_pings_and_named_events_dont() {
        let mut p = SseParser::default();
        let mut got = Vec::new();
        for l in [
            "event: build\n",
            "data: abc123\n",
            "\n",
            ": ping\n",
            "\n",
            "data: {\"a\":\n",
            "data: 1}\n",
            "\r\n",
        ] {
            got.extend(p.line(l));
        }
        assert_eq!(got, ["{\"a\":\n1}"]);
    }

    #[test]
    fn benchhuds_address_is_plain_http_with_no_path() {
        assert_eq!(
            parse_base("http://127.0.0.1:8780/").unwrap(),
            "127.0.0.1:8780"
        );
        assert!(parse_base("https://127.0.0.1:8780").is_err());
        assert!(parse_base("http://127.0.0.1:8780/events").is_err());
    }

    #[test]
    fn a_feed_from_a_fake_benchhud_lands_in_the_store() {
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let mut c = conn.unwrap();
                // Read the whole request head: it may arrive in more than one piece.
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&req).to_string();
                let body = if req.starts_with("GET /events/meter ") {
                    "event: build\ndata: x\n\ndata: {\"readout\": {\"power\": \"9.99 W\"}}\n\n"
                } else {
                    ""
                };
                let _ = write!(
                    c,
                    "HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}"
                );
                if body.is_empty() {
                    continue;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        let store = Arc::new(DataStore::default());
        spawn(&format!("http://{addr}"), store.clone()).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while store.get("psu.power").is_none() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(store.get("psu.power").unwrap().value, json!("9.99 W"));
        assert_eq!(store.get("psu.power").unwrap().by, "benchhud");
        assert_eq!(store.get("benchhud.meter").unwrap().value, json!(true));
    }
}
